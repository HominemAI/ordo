//! Building the door over one loaded program, and the platform ops it serves.

use std::sync::Arc;

use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::Pool;
use ordo_write::Fixture;

use crate::deploy::Deployment;
use crate::metrics::Metrics;

use super::access::{refresh_access_for, SwappableAccess};
use super::config::BootRefusal;
use super::custody::with_password_hint;
use super::now_secs;

/// The boot's door ([`door_for`]).
pub(super) struct BootDoor {
    pub(super) door: crate::IdentityAccess,
    /// The spaces whose members could not be read, with why.
    pub(super) unread: Vec<(String, String)>,
    /// Built from the named owners, before `members` existed.
    pub(super) before_members: bool,
}

/// Build the door over one loaded program.
///
/// **Reads every tenant's members from its own database**
/// (`plan-space-routing.md` §9.3 D-2), as [`crate::directory::routed_engine`] does,
/// rather than [`crate::deployment_engine_pooled`]: an attached tenant's
/// founding member lives in its target, per the `membership-home` ruling,
/// and a door built from the control pool alone cannot see it, which would
/// deny every request in that tenant with a door working exactly as
/// written.
///
/// **Credentials are the real provider, wired at 18d T3 / 18e U4.**
/// `credentials` is `cfg.credentials` from [`RuntimeConfig::from_env`]: a
/// [`ordo_exec::creds::Dir`] when the operator set
/// `ORDO_TENANT_CREDENTIALS=dir`, or nothing, wrapped either way by
/// [`tenant_credentials`] so `$deployment` answers with the deployment's own
/// password. A target `$spacedb` names is reached only if its label
/// answers on this node; a label this node does not hold fails at the
/// credential lookup before a dial is even attempted, the same "reported,
/// not fatal" path an unreachable target takes (see
/// [`crate::directory::Directory::unread`], printed below).
#[allow(clippy::too_many_arguments)]
pub(super) async fn door_for(
    fixture: &Fixture,
    pool: &Pool,
    token_secret: &[u8; 32],
    metrics: &Arc<Metrics>,
    recorder: Arc<ordo_secevent::Recorder>,
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    credentials: &Arc<dyn ordo_exec::route::DbCredentials>,
    named: Option<crate::first_program::NamedOwners>,
) -> Result<BootDoor, BootRefusal> {
    use crate::directory::{build_directory, prefetch, Cache, Scope};

    let template = pool.config();
    let mut cache = Cache::default();
    cache.name_owners(named);
    let reads = prefetch(pool, credentials.as_ref(), &template, Scope::All).await;
    let directory = build_directory(
        &mut cache,
        reads,
        fixture,
        pool,
        credentials.as_ref(),
        &template,
    )
    .await
    .map_err(BootRefusal::Engine)?;
    let before_members = directory.before_members;
    let (door, unread) = door_from(
        directory,
        pool,
        token_secret,
        metrics,
        recorder,
        delegations,
        revocations,
    );
    Ok(BootDoor {
        door,
        unread,
        before_members,
    })
}

/// The door over a directory already read: [`door_for`]'s second half, and
/// what [`refresh_access`] builds from its cache.
pub(super) fn door_from(
    directory: crate::directory::Directory,
    pool: &Pool,
    token_secret: &[u8; 32],
    metrics: &Arc<Metrics>,
    recorder: Arc<ordo_secevent::Recorder>,
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
) -> (crate::IdentityAccess, Vec<(String, String)>) {
    let unread_spaces = directory.unread_spaces.clone();
    // A target that could not be read denies only its own spaces (they get
    // no members and the door refuses them); the deployment still comes up.
    // Named here rather than swallowed, because "the directory is
    // incomplete" must not be silent: see `directory.rs`'s module doc.
    for line in &directory.unread {
        eprintln!("door: {}", with_password_hint(line));
    }
    let engine = directory.engine;
    let mut door = crate::IdentityAccess::sharing(
        Arc::new(engine),
        ordo_identity::TokenKey::from_secret(token_secret),
        Box::new(now_secs),
        metrics.clone(),
    )
    .with_delegations(delegations);
    // G5: the door asks the grant registry whether a share grant is live.
    door = door.with_shares(Arc::new(crate::grants::PgGrantRegistry::new(pool.clone())));
    // A token minted before a rename is read in today's names on every
    // replica: the renames come from the stored versions here.
    door = door.with_names(pool.clone());
    // The **same** deny list the routes write, so a logout the routes
    // recorded is a logout this door refuses. Two lists would be a logout
    // nothing hears about.
    if let Some(r) = revocations {
        door = door.with_revocations(r);
    }
    // The recorder the drain is already draining. Assigned rather than
    // constructed, for the reason `SwappableAccess` states.
    door.stream = recorder;
    (door, unread_spaces)
}

/// What [`platform_ops_for`] builds from. Every field is a piece the runtime
/// already holds for the door or the blob tier; none is built a second time.
pub(super) struct PlatformWiring<'a> {
    /// The metrics registry, which holds observed op cost and is what
    /// `std.deployment.observedCost` reads.
    pub(super) metrics: &'a Arc<Metrics>,
    /// This replica's name, which `std.deployment.observedCost` gives with
    /// its numbers.
    pub(super) replica: &'a str,
    /// The session policy layers, shared with the sign-in routes. `None`
    /// when the deployment has no authentication.
    pub(super) session_policy: Option<Arc<crate::session_policy::SessionPolicies>>,
    /// The password slowdown's layers, shared with the sign-in routes.
    /// `None` when the deployment has no authentication.
    pub(super) guess_limits: Option<Arc<crate::guess_limits::GuessLimits>>,
    /// A person's verified email address and the requirement, shared with
    /// the sign-in routes and the door. `None` without authentication.
    pub(super) contact: Option<Arc<crate::contact_email::ContactEmails>>,
    /// Console keys, shared with the sign-in routes (G14). `None` with no
    /// sign-in.
    pub(super) console_keys: Option<Arc<crate::console_keys::ConsoleKeys>>,
    /// The app secrets (backend functions), shared with [`Runtime::secrets`].
    pub(super) secrets: &'a Arc<crate::secrets::SecretStore>,
    /// What a completed credential reset does to the person's second factors.
    pub(super) redeem_hook: crate::credential_ops::RedeemHook,
    /// The second-step levels the admission op writes a tenant's choice to.
    pub(super) second_levels: &'a Arc<crate::second_factors::SecondStepLevels>,
    pub(super) pool: &'a Pool,
    pub(super) keys: &'a Arc<dyn KeyProvider>,
    pub(super) access: &'a Arc<SwappableAccess>,
    pub(super) delegations: &'a Arc<crate::delegation::PgDelegationRegistry>,
    /// **The deployment's one pool resolver** (18d T2), handed in rather
    /// than built here. `exit_ops.rs`' own doc has said since it was
    /// written that it should be given `Spaces::pools()`: export, erasure
    /// and a chain proof each reach a space's rows without going through
    /// `Spaces::resolve`, so a resolver of their own is a second answer to
    /// which database those rows are in. An export that read the control
    /// database for a tenant attached elsewhere would produce an empty
    /// bundle and call it a disclosure.
    pub(super) pools: &'a Arc<dyn ordo_exec::route::PoolResolver>,
    /// The space resolver itself, for a platform op that writes through the
    /// protocol into a tenant's chain (a leave, 27aq) and so needs the
    /// tenant's executor and chain head, not only its pool.
    pub(super) spaces: &'a Arc<crate::spaces::Spaces>,
    pub(super) exit_bundles: Option<std::path::PathBuf>,
    /// `std.space.import`'s staging root, present exactly when the op is
    /// registered.
    pub(super) import_bundles: Option<std::path::PathBuf>,
    /// The blob door the op path holds, handed on rather than rebuilt, so an
    /// import's uploads are the same uploads the HTTP blob route makes
    /// (`plan-blob-chain.md` C1-C8: one upload path).
    pub(super) blob_door: Option<Arc<dyn ordo_exec::import::BlobDoor>>,
    pub(super) attest: bool,
    /// The deployment's own space, which is the only space
    /// `std.deployment.apply` answers in. See `crate::apply_op`'s module
    /// doc for the three checks that stack behind that op and for why this
    /// one is a name rather than `is_system_space`.
    pub(super) home: SpaceId,
    pub(super) stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
    pub(super) pipeline: Option<Arc<ordo_blob::BlobPipeline>>,
    /// The tenants' own CORS origins, which `std.space.setOrigins` writes.
    pub(super) origins: Arc<crate::tenant_origins::TenantOriginMap>,
    /// The deployment whose schema a new tenant's database receives
    /// (18d T8). `None` in the paths that assemble platform ops before a
    /// deployment exists; `std.space.create` and sign-up then make no
    /// tenant, and say so, rather than make one with nowhere to serve it.
    pub(super) serving: Option<&'a Arc<Deployment>>,
    /// The credential **labels** this node holds, for a target's dial.
    pub(super) credentials: &'a Arc<dyn ordo_exec::route::DbCredentials>,
    /// `std.space.attachBucket`'s state (18p U6), present exactly when
    /// [`buckets_wired`] says the op is registered. Built in [`assemble`]
    /// rather than here, because it needs the bucket half of the credential
    /// provider and the deployment's own store identity, and both are
    /// read where `cfg` is still whole — the same reason
    /// `bucket_credentials_for_routing` is called there.
    pub(super) buckets: Option<Arc<crate::bucket_ops::BucketOps>>,
    /// The membership commands rebuild the door on this replica when they
    /// change who is in a space (E3), which needs what `AccessRefresh`
    /// needs. `None` where no deployment is serving, and then a command
    /// announces and leaves this replica to its timer.
    pub(super) members: Option<MemberWiring<'a>>,
    /// The owners the deployment names, for the first apply
    /// ([`crate::first_program`]).
    pub(super) named_owners: Option<crate::first_program::NamedOwners>,
    /// The key `std.deployment.pruneLog` checks a cut with when the caller
    /// gives none: the prune worker's.
    pub(super) prune_verifier: Option<ordo_commandlog::CheckpointVerifier>,
    /// Recovery, filled in once the authentication state has built it. The
    /// deployment owner's recovery ops hold this and refuse until it is set.
    pub(super) recovery: crate::identity_ops::RecoveryHandle,
    /// The deployment's recovery settings.
    pub(super) recovery_policy: crate::recovery::RecoveryPolicy,
    /// What the environment says about self-serve provisioning (P2).
    pub(super) provisioning: crate::self_serve::SelfServeConfig,
    /// Runs the acl rows of an accepted share as the sharer (G3).
    pub(super) acl: Option<Arc<dyn crate::share_accept::AclRunner>>,
}

/// What the membership commands need beyond the pieces every op shares.
pub(super) struct MemberWiring<'a> {
    pub(super) token_secret: [u8; 32],
    pub(super) metrics: &'a Arc<Metrics>,
    pub(super) deployment: &'a Arc<Deployment>,
    /// A directory reader, so an admission names a principal that exists.
    pub(super) directory: Option<Arc<dyn ordo_identity::DirectoryStore>>,
    /// Tickets, for the invitation way in (E4). Present exactly when the
    /// deployment has authentication, because a ticket is redeemed by a
    /// person who is signing in.
    pub(super) tickets: Option<Arc<crate::tickets::Tickets>>,
    /// The ways in a tenant on this deployment may switch on: what
    /// `ORDO_AUTH_PROVISIONING` now means.
    pub(super) ceiling: crate::admission::Ceiling,
    /// The credential ops' state (E6). Present exactly when the deployment
    /// has authentication.
    pub(super) credentials: Option<CredentialWiring>,
}

/// What the password give and the reset need that only authentication has.
pub(super) struct CredentialWiring {
    pub(super) store: Arc<dyn ordo_identity::CredentialStore>,
    pub(super) revocations: Arc<dyn ordo_identity::session::SessionRevocations>,
    pub(super) session_max_secs: u64,
    pub(super) allow_temporary: bool,
}

/// The platform ops' state, wired from the runtime's own pieces.
///
/// **The engine is read through the door, on every call.** A program swap
/// installs a rebuilt `IdentityAccess` with a new engine, so the engine
/// handed to `PlatformOps::new` is only the boot's; the engine source
/// follows `SwappableAccess::current` and is what `callersOf` answers from.
///
/// What is wired here must match [`platform_specs`]: state for exactly the
/// ops registered, and nothing for the rest.
pub(super) async fn platform_ops_for(
    mut w: PlatformWiring<'_>,
) -> Result<Arc<crate::platform_ops::PlatformOps>, BootRefusal> {
    // The grant registry `callersOf`'s token column reads. Consent writes
    // land in the same table; the door never consults it to admit a request.
    let grants = Arc::new(crate::grants::PgGrantRegistry::new(w.pool.clone()));
    grants
        .ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;

    let share_grants: Arc<dyn ordo_identity::grants::GrantRegistry> = grants.clone();
    let release_grants: Arc<dyn ordo_identity::grants::GrantRegistry> = grants.clone();
    let consent_grants: Arc<dyn ordo_identity::grants::GrantRegistry> = grants.clone();
    let live = w.access.clone();
    let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(now_secs);
    let stream = w.access.recorder.clone();
    let pools = w.pools.clone();
    let delegations: Arc<dyn ordo_identity::delegation::DelegationRegistry> = w.delegations.clone();
    let finisher = Arc::new(crate::tenant_erased::Finisher::new(
        w.pool.clone(),
        w.credentials.clone(),
        ordo_exec::PoolConfig::from_env(),
        crate::tenant_erased::Finisher::grace_from_env(),
    ));

    let mut ops = crate::platform_ops::PlatformOps::new(
        w.access.current().engine.clone(),
        grants,
        now.clone(),
    )
    .with_engine_source(Arc::new(move || live.current().engine.clone()))
    .with_delegations(delegations);

    ops = with_exit_and_attest(ops, &mut w, pools, &finisher, &now, &stream);
    let ctx = OpsCtx { w: &w, now, stream };
    let (ops, tenants) = with_apply_and_tenants(ops, &ctx);

    // E3: the membership commands. Always wired, because they are always
    // registered. The refresh hook rebuilds the door on this replica so a
    // suspension is refused on the next request, and `MemberOps` announces
    // on `ordo.members` so every other replica does the same.
    let members = member_ops(&ctx, &tenants);
    let ops = match (w.named_owners.clone(), members.refresh.clone()) {
        (Some(owners), Some(rebuild)) => {
            let access = w.access.clone();
            ops.with_first_program(Arc::new(crate::first_program::FirstProgram {
                owners,
                pool: w.pool.clone(),
                before_members: Arc::new(move || access.before_members()),
                rebuild,
            }))
        }
        _ => ops,
    };
    let ops = with_admission_settings(ops, &ctx).await?;
    let ops = with_account_ops(ops, &ctx, &members).await?;
    let ops = with_credential_ops(ops, &ctx, &members).await?;
    let ops = with_sharing(ops, &ctx, &members, share_grants).await?;
    let ops = with_recovery_and_release(ops, &ctx, members, release_grants).await?;
    let ops = with_tenant_admin(ops, &ctx).await?;
    let mut ops = with_consent_and_reap(ops, &ctx, consent_grants).await?;

    ops = ops.with_origins(w.origins.clone());
    // A tenant's list of calling spaces let in
    // (`plan-federation-service-spaces.md` I2): its table beside
    // `$spaceorigins`, in the deployment's own database.
    // The door reads the list from memory (I3); a change written here is
    // held on this replica at once.
    let mut grantees = crate::space_grantees::SpaceGrantees::new(w.pool.clone())
        .with_stream(w.access.recorder.clone());
    if let Some(peer) = w.access.peer() {
        grantees = grantees.with_let_in(peer.let_in());
    }
    grantees
        .ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    ops = ops.with_space_grantees(Arc::new(grantees));
    // API keys under a grant (`design-public-path.md` §7, K1).
    // The door proves a key from memory (K2); one issued or revoked here is
    // held on this replica at once.
    let mut keys = crate::grant_keys::GrantKeys::new(
        w.pool.clone(),
        crate::grant_keys::KeySettings::in_force(),
    )
    .with_stream(w.access.recorder.clone());
    if let Some(peer) = w.access.peer() {
        keys = keys.with_held(peer.grant_keys());
    }
    keys.ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    ops = ops.with_grant_keys(Arc::new(crate::grant_keys::GrantKeyOps {
        keys,
        home: w.home.0.clone(),
        now: ctx.now.clone(),
    }));
    Ok(Arc::new(ops))
}

/// What the platform ops' wiring steps share: the wiring, the clock, and
/// the security stream every op records to.
struct OpsCtx<'c, 'a> {
    w: &'c PlatformWiring<'a>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    stream: Arc<ordo_secevent::Recorder>,
}

/// The exit ops, the bucket attachment and attestation, each where it is
/// configured. Takes the fields only these ops consume.
fn with_exit_and_attest(
    mut ops: crate::platform_ops::PlatformOps,
    w: &mut PlatformWiring<'_>,
    pools: Arc<dyn ordo_exec::route::PoolResolver>,
    finisher: &Arc<crate::tenant_erased::Finisher>,
    now: &Arc<dyn Fn() -> u64 + Send + Sync>,
    stream: &Arc<ordo_secevent::Recorder>,
) -> crate::platform_ops::PlatformOps {
    if let Some(bundles) = w.exit_bundles.take() {
        ops = ops.with_exit(Arc::new(crate::exit_ops::ExitOps {
            pool: w.pool.clone(),
            pools: pools.clone(),
            keys: w.keys.clone(),
            policy: ordo_exec::cadence::LogPolicy::DEFAULT,
            bundles,
            imports: w.import_bundles.clone(),
            door: w.blob_door.clone(),
            stream: Some(stream.clone()),
            blobs: w.pipeline.take(),
            stores: w.stores.take(),
            finish: Some(finisher.clone()),
            now: now.clone(),
        }));
    }
    // 18p U6. Present exactly when `platform_specs` registered the op, so
    // the `PlatformOps` invariant holds in both directions: no registered
    // op without state, and no state for an op nobody can call.
    if let Some(buckets) = w.buckets.take() {
        ops = ops.with_buckets(buckets);
    }
    if w.attest {
        ops = ops.with_attest(Arc::new(crate::attest_ops::AttestOps {
            pool: w.pool.clone(),
            pools,
            policy: ordo_exec::cadence::LogPolicy::DEFAULT,
            stream: Some(stream.clone()),
            mint_secret: Arc::new(|| {
                let mut secret = vec![0u8; 32];
                ordo_crypto::fill_random(&mut secret);
                secret
            }),
            now: now.clone(),
        }));
    }
    ops
}

/// The deploy door, the peer ops, the tenant ops and staging clones.
fn with_apply_and_tenants(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
) -> (
    crate::platform_ops::PlatformOps,
    Arc<crate::tenant_ops::TenantOps>,
) {
    let OpsCtx { w, now, stream } = ctx;
    // 18l. Always, matching `platform_specs`: the state is the control
    // pool and the deployment's own space, and every assembled deployment
    // has both.
    // T7 R-S3: the deploy door applies to every database this deployment
    // serves from, through the same resolver everything else resolves
    // through, and holds the activation back unless every one took it.
    let apply = crate::apply_op::DeploymentOps::recording(
        w.pool.clone(),
        w.pools.clone(),
        &w.home.0,
        Some(stream.clone()),
    );
    ops = ops.with_apply(apply.clone());
    // Step G4 of `plan-federation-grants.md`: the ops between Ordo
    // deployments. The door for other deployments and the client are given
    // to them once each is built.
    ops = ops.with_peer(crate::peer_ops::PeerOps::new(
        w.pool.clone(),
        &w.home.0,
        now.clone(),
    ));
    // 17aa piece 3. Always, for `with_apply`'s reason and one more: the
    // `KeyProvider` is here already (`ExitOps` took it above), and a
    // deployment that registered `std.space.create` and wired nothing for
    // it would accept a tenant and create nothing.
    // 18d T8: the routing half, when the caller has one to give. This is
    // what gives `provision_space_on` and `prepare_target` their first
    // production caller — until now nothing outside a test called either,
    // so no deployment put any tenant on a database of its own.
    let tenants = match w.serving {
        Some(serving) => crate::tenant_ops::TenantOps::with_routing(
            w.pool.clone(),
            w.keys.clone(),
            &w.home.0,
            crate::tenant_ops::Routing {
                serving: serving.clone(),
                // Answers `$deployment` with the deployment's own password,
                // which is what lets a deployment that installed no
                // credential directory still give every tenant a database
                // on its own cluster. See [`tenant_credentials`].
                credentials: w.credentials.clone(),
                // The shape, not an address: the address is on the
                // attachment. Sizes and timeouts come from this
                // deployment's own configuration so a tenant's pool is
                // built like every other.
                template: ordo_exec::PoolConfig::from_env(),
                // R-X3, read once here at the edge rather than inside the
                // check. See `provision::HostAllowlist`.
                // Plus the two hosts this deployment configured itself,
                // which D-S6 makes allowed by definition: *"if i defined it
                // on my platform it is allowed."* Otherwise an unset
                // `ORDO_PG_ATTACH_HOSTS` would refuse a deployment its own
                // default tenant cluster, and no tenant could be created
                // until an operator named their own server back to them.
                hosts: crate::provision::HostAllowlist::from_env()
                    .allowing(&w.pool.config().host)
                    .allowing(&crate::tenant_ops::TenantCluster::from_env(&w.pool.config()).host),
                // Level 3, read once at the edge for the same reason.
                // Defaults to this deployment's own cluster, so a
                // deployment that configures nothing still gives every
                // tenant a database.
                default_cluster: crate::tenant_ops::TenantCluster::from_env(&w.pool.config()),
                stream: Some(stream.clone()),
            },
        ),
        None => crate::tenant_ops::TenantOps::new(w.pool.clone(), w.keys.clone(), &w.home.0),
    };
    ops = ops.with_tenants(tenants.clone());
    // Staging clones (`plan-versions.md` §3.4). Always, for `with_apply`'s
    // reason: the specs are always registered. A clone of a tenant with a
    // database of its own gets one here, as a new tenant does.
    ops = ops.with_clones(Arc::new(crate::clones::CloneOps {
        apply,
        keys: w.keys.clone(),
        access: w.access.clones().unwrap_or_default(),
        tenants: Some(tenants.clone()),
    }));
    (ops, tenants)
}

/// The membership commands' state, with the refresh hook that rebuilds this
/// replica's door, and the tenant ops told of it.
fn member_ops(
    ctx: &OpsCtx<'_, '_>,
    tenants: &Arc<crate::tenant_ops::TenantOps>,
) -> Arc<crate::member_ops::MemberOps> {
    let OpsCtx { w, now, stream } = ctx;
    let (refresh, directory) = match &w.members {
        Some(m) => {
            let (deployment, pool, metrics) =
                (m.deployment.clone(), w.pool.clone(), m.metrics.clone());
            let (access, delegations) = (w.access.clone(), w.delegations.clone());
            let (credentials, secret) = (w.credentials.clone(), m.token_secret);
            let hook: crate::member_ops::Refresh = Arc::new(move |space: &str| {
                let (deployment, pool, metrics) =
                    (deployment.clone(), pool.clone(), metrics.clone());
                let (access, delegations) = (access.clone(), delegations.clone());
                let (credentials, secret) = (credentials.clone(), secret);
                let space = space.to_string();
                Box::pin(async move {
                    refresh_access_for(
                        &deployment,
                        &pool,
                        &secret,
                        &metrics,
                        &access,
                        delegations,
                        &credentials,
                        &space,
                    )
                    .await
                    .map_err(|e| e.to_string())
                })
            });
            (Some(hook), m.directory.clone())
        }
        None => (None, None),
    };
    // 25e: a tenant made here is served by this replica's door before
    // its maker is answered.
    if let Some(hook) = &refresh {
        tenants.refresh_with(hook.clone());
    }
    // Owner, 2026-10-21: the setup settings, and the door's view of the
    // own tenants being set up.
    tenants.set_setup(w.provisioning.setup);
    w.access.wire_not_ready(tenants.not_ready());
    Arc::new(crate::member_ops::MemberOps {
        control: w.pool.clone(),
        pools: w.pools.clone(),
        directory,
        stream: Some(stream.clone()),
        refresh,
        now: now.clone(),
        managed: w
            .members
            .as_ref()
            .and_then(|m| m.credentials.as_ref())
            .map(|_| crate::credential_ops::ManagedStore::new(w.pool.clone())),
    })
}

/// The admission table, the tenants' levels and presence acceptance, the
/// self-serve setting, observed cost.
async fn with_admission_settings(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    // E4: admission policy, under the deployment's ceiling. Its table is
    // the deployment's own record about a tenant, so it is created here
    // with the others rather than by an operator command.
    crate::admission::ensure_table(w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // The tenants' second-step levels, read now that their table exists.
    // Unread is a deployment whose tenants require nothing yet.
    let _ = w.second_levels.load(w.pool).await;
    // The connections each tenant accepts a two-step claim from. Unread
    // is no tenant accepting any, the safe direction.
    if let Some(acceptance) = crate::presence::upstream() {
        let _ = crate::admission::load_presence_from(w.pool, &acceptance).await;
    }
    // The claim code was removed (owner, 2026-10-30). A deployment that
    // still sets it boots; the log says it is ignored and names the
    // first-comer setting. Its stored row is left for the later
    // release's drop migration.
    if let Some(note) = crate::admission::ignored_claim_code_note(&|k: &str| std::env::var(k).ok())
    {
        eprintln!("  {note}");
    }
    // P2: the self-serve provisioning setting and its limits. The
    // environment seeds them on a boot that finds nothing stored.
    crate::self_serve::ensure_table(w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let self_serve = crate::self_serve::SelfServeStore::new(w.pool.clone());
    for note in crate::self_serve::boot(&self_serve, &w.provisioning, now())
        .await
        .map_err(|detail| BootRefusal::Invalid {
            var: crate::self_serve::MODE_ENV,
            detail: detail.to_string(),
        })?
    {
        eprintln!("  {note}");
    }
    ops = ops.with_observed_cost(Arc::new(crate::observed_cost::ObservedCostOps {
        costs: w.metrics.clone(),
        home: w.home.0.clone(),
        node: w.replica.to_string(),
    }));
    ops = ops.with_self_serve(Arc::new(crate::self_serve::SelfServeOps {
        store: self_serve,
        home: w.home.0.clone(),
        now: now.clone(),
        stream: Some(stream.clone()),
    }));
    Ok(ops)
}

/// The listeners each tenant's version declares, for the ops over its
/// command log: `None` for a tenant whose version this node has not loaded.
fn listeners_served(serving: Option<&Arc<Deployment>>) -> crate::command_log_ops::Served {
    let serving = serving.cloned();
    Arc::new(move |space: &str| {
        let (loaded, _) = serving.as_ref()?.for_space(space).ok()?;
        Some(crate::routines::listener_keys(
            &loaded.fixture.schema,
            &loaded.version,
        ))
    })
}

/// The sign-in settings ops, touches, secrets, function runs, console keys,
/// guests and admission.
async fn with_account_ops(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
    members: &Arc<crate::member_ops::MemberOps>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    if let Some(p) = w.session_policy.clone() {
        ops = ops.with_session_policy(p);
    }
    if let Some(g) = w.guess_limits.clone() {
        ops = ops.with_guess_limits(g);
    }
    // The touches tenants may choose (owner, 2026-11-05).
    crate::tenant_touches::ensure_table(w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    ops = ops.with_touches(Arc::new(
        crate::tenant_touches::TouchOps::on_pool(w.pool, w.home.0.clone())
            .with_stream(stream.clone()),
    ));
    if let Some(c) = w.contact.clone() {
        ops = ops.with_contact(c);
    }
    ops = ops.with_secrets(Arc::new(crate::secrets::SecretOps {
        store: w.secrets.clone(),
        now: now.clone(),
        stream: Some(stream.clone()),
    }));
    ops = ops.with_fn_runs(Arc::new(crate::fn_runs::FnRunOps {
        control: w.pool.clone(),
        home: w.home.0.clone(),
    }));
    ops = ops.with_command_log(Arc::new(crate::command_log_ops::CommandLogOps {
        control: w.pool.clone(),
        pools: w.pools.clone(),
        home: w.home.0.clone(),
        served: listeners_served(w.serving),
        verifier: w.prune_verifier.clone(),
        stream: Some(stream.clone()),
        now: now.clone(),
    }));
    if let Some(keys) = w.console_keys.clone() {
        ops = ops.with_console_keys(Arc::new(crate::console_keys::ConsoleKeyOps {
            keys,
            revocations: w.access.revocations.clone(),
            now: now.clone(),
            stream: Some(stream.clone()),
        }));
    }
    ops = ops.with_guest(Arc::new(crate::auth::guest::GuestOps {
        store: crate::auth::guest::GuestStore::new(w.pool.clone()),
        home: w.home.0.clone(),
        now: now.clone(),
        stream: Some(stream.clone()),
    }));
    ops = ops.with_admission(Arc::new(crate::admission::Admission {
        members: members.clone(),
        store: crate::admission::PolicyStore::new(w.pool.clone())
            .with_levels(w.second_levels.clone()),
        tickets: w.members.as_ref().and_then(|m| m.tickets.clone()),
        ceiling: w
            .members
            .as_ref()
            .map(|m| m.ceiling.clone())
            .unwrap_or_else(crate::admission::Ceiling::invitation_only),
        home: Some(w.home.0.clone()),
    }));
    Ok(ops)
}

/// E6 and E7: the password give and the reset, and what deleting a tenant
/// does to the people it made, where there are credentials.
async fn with_credential_ops(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
    members: &Arc<crate::member_ops::MemberOps>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    // E6: the password give and the reset, where there are credentials.
    if let Some(c) = w.members.as_ref().and_then(|m| m.credentials.as_ref()) {
        crate::credential_ops::ensure_table(w.pool)
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        let m = w.members.as_ref().expect("credentials imply members");
        if let (Some(directory), Some(tickets)) = (m.directory.clone(), m.tickets.clone()) {
            ops = ops.with_credentials(Arc::new(crate::credential_ops::CredentialOps {
                members: members.clone(),
                directory,
                credentials: c.store.clone(),
                hasher: Arc::new(ordo_identity::Argon2idHasher::new()),
                tickets,
                managed: crate::credential_ops::ManagedStore::new(w.pool.clone()),
                revocations: c.revocations.clone(),
                session_max_secs: c.session_max_secs,
                allow_temporary: c.allow_temporary,
                control: w.pool.clone(),
                after_redeem: w.redeem_hook.clone(),
            }));
            // E7: what deleting a tenant does to the people it made.
            // Wired where `$managed` exists, which is where credentials
            // are.
            ops = ops.with_identities(Arc::new(crate::tenant_identities::TenantIdentities {
                control: w.pool.clone(),
                connections: Arc::new(crate::tenant_identities::NoConnections),
                revocations: Some(c.revocations.clone()),
                session_max_secs: c.session_max_secs,
                stream: Some(stream.clone()),
                now: now.clone(),
            }));
        }
    }
    Ok(ops)
}

/// Invitations, sharing and share links, where tickets exist.
async fn with_sharing(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
    members: &Arc<crate::member_ops::MemberOps>,
    share_grants: Arc<dyn ordo_identity::grants::GrantRegistry>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    // G2: sharing between tenants, where tickets exist (authentication).
    if let Some(tickets) = w.members.as_ref().and_then(|m| m.tickets.clone()) {
        // 24e: invitations, on the same tickets.
        ops = ops.with_invite(Arc::new(crate::invite_ops::InviteOps {
            tickets: tickets.clone(),
            stream: Some(stream.clone()),
            now: now.clone(),
        }));
        let max_secs =
            crate::share_ops::max_secs_from_env().map_err(|detail| BootRefusal::Invalid {
                var: crate::share_ops::MAX_SECS_ENV,
                detail,
            })?;
        ops = ops.with_share(Arc::new(crate::share_ops::ShareOps {
            tickets,
            stream: Some(stream.clone()),
            now: now.clone(),
            max_secs,
            grants: share_grants,
            members: members.clone(),
            accept: w.acl.clone().map(|acl| {
                let live = w.access.clone();
                crate::share_accept::AcceptWiring {
                    engine: Arc::new(move || live.current().engine.clone()),
                    acl,
                }
            }),
        }));
        // L1 to L3: open share links, on the same share state.
        if let Some(share) = ops.share.clone() {
            let settings = crate::share_links::LinkSettings::from_env()
                .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
            crate::share_links::ensure_table(&share.members.control)
                .await
                .map_err(|e| BootRefusal::Database(e.to_string()))?;
            ops = ops.with_links(Arc::new(
                crate::share_links::ShareLinks::new(share, settings).with_home(w.home.0.clone()),
            ));
        }
    }
    Ok(ops)
}

/// Recovery and succession, leaving a tenant, profiles, and the membership
/// commands themselves.
async fn with_recovery_and_release(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
    members: Arc<crate::member_ops::MemberOps>,
    release_grants: Arc<dyn ordo_identity::grants::GrantRegistry>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, .. } = ctx;
    // Recovery R5: the deployment owner's recovery and succession ops.
    // They read the person's directory, change a tenant's owner through
    // the membership commands' own store, and reach recovery through the
    // handle the authentication state fills.
    // A tenant's part (R6): who it created, and what it has chosen about
    // holding a recovered person. `$managed` exists where credentials do.
    crate::recovery_hold::ensure_table(w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let managed = w
        .members
        .as_ref()
        .and_then(|m| m.credentials.as_ref())
        .map(|_| crate::credential_ops::ManagedStore::new(w.pool.clone()));
    let grants_for_succession = ops.grants.clone();
    ops = ops.with_identity(Arc::new(crate::identity_ops::IdentityOps {
        recovery: w.recovery.clone(),
        directory: w.members.as_ref().and_then(|m| m.directory.clone()),
        members: members.clone(),
        home: w.home.0.clone(),
        managed,
        tenants: Some(crate::recovery_hold::TenantRecovery::new(
            w.pool.clone(),
            w.recovery_policy.hold_default,
        )),
        // Completing a succession ends the departed owners' delegations
        // and their grants to apps, through the consent records.
        consents: Some(crate::consent::Consents {
            pool: w.pool.clone(),
            delegations: w.delegations.clone(),
            grants: grants_for_succession,
        }),
    }));
    // 27aq: leaving a tenant reads the release rule of the program being
    // served, on every call, and writes through the protocol into the
    // tenant's chain.
    // The name a leaver's seat keeps is the app developer's choice
    // (owner, 2026-10-06): kept unless `ORDO_MEMBER_LEFT_NAME` says
    // otherwise. A value that cannot be used refuses the boot by name.
    let left_name =
        crate::release_ops::left_name_from_env().map_err(|detail| BootRefusal::Invalid {
            var: crate::release_ops::LEFT_NAME_ENV,
            detail,
        })?;
    ops = ops.with_release(Arc::new(crate::release_ops::ReleaseOps {
        members: members.clone(),
        spaces: w.spaces.clone(),
        grants: Some(release_grants),
        left_name,
    }));
    // 27ah: a tenant's own profile and groups, written into the tenant's
    // chain through the same resolver an op call uses.
    {
        let live = w.access.clone();
        ops = ops.with_profiles(Arc::new(crate::profile_ops::ProfileOps {
            spaces: w.spaces.clone(),
            members: members.clone(),
            engine: Arc::new(move || live.current().engine.clone()),
        }));
    }
    ops = ops.with_members(members);
    Ok(ops)
}

/// Pausing, settings, the tenant list, the security record and quotas.
async fn with_tenant_admin(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    // 27ar: pausing a tenant. Always wired: the gate reads the register on
    // every op call, and the register is loaded here from the registry so a
    // tenant paused before this boot is refused from the first request.
    crate::pause::reload(w.spaces, w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // G7: the deployment's settings, from this process's variables (each
    // secret's value dropped before it is held) and the stored ones.
    ops = ops.with_settings(Arc::new(crate::settings::SettingsOps::from_vars(
        w.pool.clone(),
        w.home.0.clone(),
        std::env::vars().collect(),
    )));
    // G4: the list of tenants, beside pausing them.
    ops = ops.with_tenant_list(Arc::new(crate::fleet::TenantListOps {
        control: w.pool.clone(),
        home: w.home.0.clone(),
        spaces: Some(w.spaces.clone()),
    }));
    // G8: the deployment's own security record, which the security drain
    // writes to the control database.
    ops = ops.with_security_record(Arc::new(crate::security_record::SecurityRecordOps {
        control: w.pool.clone(),
        home: w.home.0.clone(),
    }));
    // G9: the quotas, enforced when the usage ledger is on.
    ops = ops.with_quotas(Arc::new(crate::quotas::QuotaOps {
        control: w.pool.clone(),
        home: w.home.0.clone(),
        enforced: w.metrics.usage_enabled(),
        stream: Some(stream.clone()),
        now: now.clone(),
    }));
    ops = ops.with_pause(Arc::new(crate::pause::PauseOps {
        control: w.pool.clone(),
        spaces: w.spaces.clone(),
        home: w.home.0.clone(),
        stream: Some(stream.clone()),
        now: now.clone(),
    }));
    Ok(ops)
}

/// The consent ceremony and `std.space.reap`.
async fn with_consent_and_reap(
    mut ops: crate::platform_ops::PlatformOps,
    ctx: &OpsCtx<'_, '_>,
    consent_grants: Arc<dyn ordo_identity::grants::GrantRegistry>,
) -> Result<crate::platform_ops::PlatformOps, BootRefusal> {
    let OpsCtx { w, now, stream } = ctx;
    // 11-15: `std.space.reap`. Always wired, for `with_tenants`' reason —
    // a deployment that creates tenants can leave a failed one behind, and
    // the op that releases it must not depend on configuration the failure
    // might itself have been about.
    // 11-4b: the consent ceremony, over the same registries the door and
    // `callersOf` read. Its settings refuse the boot by name.
    let settings = crate::consent::Settings::from_env()
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    crate::consent::Ceremony::ensure_table(w.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    {
        let live = w.access.clone();
        ops = ops.with_consent(Arc::new(crate::consent::Ceremony {
            pool: w.pool.clone(),
            delegations: w.delegations.clone(),
            grants: consent_grants,
            engine: Arc::new(move || live.current().engine.clone()),
            spaces: w.spaces.clone(),
            stream: Some(stream.clone()),
            now: now.clone(),
            settings,
        }));
    }

    ops = ops.with_reap(Arc::new(crate::reap_op::ReapOps {
        pool: w.pool.clone(),
        keys: w.keys.clone(),
        home: w.home.0.clone(),
        credentials: w.credentials.clone(),
        template: ordo_exec::PoolConfig::from_env(),
        stream: Some(stream.clone()),
        now: now.clone(),
    }));
    Ok(ops)
}
