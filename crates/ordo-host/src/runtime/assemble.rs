//! Assembly: the `Runtime` a deployment becomes, `assemble`, the startup
//! log, and the accessors on `Runtime`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ordo_api::ApiState;
use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::{Pool, PoolConfig};

use crate::deploy::{self, Deployment, LoadRefusal};
use crate::metrics::Metrics;
use crate::secdrain::SecurityDrain;
use crate::serve::PlatformState;

use super::access::SwappableAccess;
use super::blob::{blob_needed, SharedSigner};
use super::config::{
    store_pool_config, temporary_passwords_from, AuthConfig, BlobBinding, BlobRouting, BootRefusal,
    RuntimeConfig,
};
use super::credentials::{
    bucket_credentials_for_routing, buckets_wired, platform_specs, report_deployment_owners,
    tenant_credentials,
};
use super::custody::{build_custody, census, connect_refusal, meter_custody, reconcile_at_boot};
use super::door::{
    door_for, platform_ops_for, BootDoor, CredentialWiring, MemberWiring, PlatformWiring,
};
use super::now_secs;
use super::supervisor::{prune_verifier, start_supervisor};
// Defined beside the routines that build it; the old path stays.
pub use crate::routines::TriggerWiring;

// ── assembly ─────────────────────────────────────────────────────────────

/// A deployment, assembled and not yet listening.
pub struct Runtime {
    /// What the startup log prints for custody. A label, never material.
    pub custody_label: &'static str,
    /// Tightened settings this running deployment still sets, printed last
    /// in the startup log and reported on `/health/deep`
    /// ([`crate::tightened`]).
    pub warnings: Vec<crate::tightened::Tightened>,
    /// Recorded, printed, and acted on by nothing — see
    /// [`RuntimeConfig::from_env`].
    pub apex_domain: Option<String>,
    /// The CORS allowlist the door is wrapped in; see [`door`].
    pub cors: Option<ordo_api::cors::CorsPolicy>,
    /// The tenants' own CORS origins, layered on `cors` by [`door`].
    pub tenant_origins: Arc<crate::tenant_origins::TenantOriginMap>,
    /// Proxy mode's pacer (`crate::proxy`). `None` is proxy mode off: no
    /// decision uses a client address.
    pub pacer: Option<Arc<crate::proxy::Pacer>>,
    pub cfg_addr: SocketAddr,
    pub shutdown_grace: Duration,
    pub space: SpaceId,
    /// What this boot found, or did, about the system space. Printed,
    /// because a space the platform created without being asked is exactly
    /// the kind of thing an operator should read in the log rather than
    /// discover in a table.
    pub system_space: crate::provision::SystemSpace,
    pub pg: PoolConfig,
    pub pool: Pool,
    /// The control database's record of every signed head
    /// (`restore-witness`, R2d). Over [`Runtime::pool`], which *is* the
    /// control pool: `assemble` boots with it and `AttachedPools::control`
    /// is built from it. The checkpoint worker writes through this handle
    /// and the boot reconciliation reads it.
    pub witness: ordo_exec::witness::Witness,
    /// What the boot's reconciliation found, per space (17aa). Printed by
    /// [`Runtime::print_startup`]; the live answer for as long as the
    /// process runs is the resolver's quarantine register, which
    /// `/health/ready` reads.
    pub reconciled: Vec<(String, crate::spaces::Reconciled)>,
    pub keys: Arc<dyn KeyProvider>,
    /// The tenant credential provider (18d T3, 18e U4): a real
    /// [`ordo_exec::creds::Dir`] when `ORDO_TENANT_CREDENTIALS=dir`, or the
    /// empty [`ordo_exec::route::Installed`] when nothing was configured.
    /// Held so a deploy or a member-added rebuild ([`refresh_access`],
    /// [`spawn_deploy_listener`]) reuses the boot's own provider rather than
    /// re-reading the environment and the mount a second time.
    pub credentials: Arc<dyn ordo_exec::route::DbCredentials>,
    pub deployment: Arc<Deployment>,
    pub access: Arc<SwappableAccess>,
    pub metrics: Arc<Metrics>,
    pub api: ApiState,
    pub platform: PlatformState,
    pub secdrain: SecurityDrain,
    /// Whether `ORDO_SECURITY_CHECKPOINT_KEY` is set: the enabling
    /// condition of the `secevent.checkpoint` and `secevent.retain` workers
    /// (R3).
    pub security_checkpoint: bool,
    /// Kept for the swap path, which writes the deployment owners on the
    /// first `apply` of a deployment that booted against an empty database.
    pub(super) deployment_owners: Vec<String>,
    /// Kept for the swap path, which rebuilds the door.
    pub(super) token_secret: [u8; 32],
    pub(super) delegations: Arc<crate::delegation::PgDelegationRegistry>,
    /// The invalidation bus, kept concrete so that a tenant created after
    /// boot can be listened to (`PgInvalidationBus::refresh`).
    pub(super) pg_bus: Arc<crate::invalidation::PgInvalidationBus>,
    /// The live reads of each granter's grant (step G10), when this
    /// deployment has a client for other deployments' doors. Started with
    /// the deploy listener, which nudges it when the served versions move.
    pub(super) peer_watch: Option<Arc<crate::peer_watch::PeerWatch>>,
    /// The census the startup log prints and `serve` re-prints nothing of.
    pub disabled: Vec<(String, String)>,
    /// What the startup log prints for the authentication surface. `None`
    /// is a deployment that verifies tokens somebody else minted, which is
    /// what every deployment built from this source was before **20b**.
    pub auth_label: Option<String>,
    /// What the startup log prints for passkeys: the relying-party id and
    /// how many origins may run a ceremony. `None` when `passkey` is not a
    /// method.
    pub passkey_label: Option<String>,
    /// What recovery settled on, for the startup log. Present with
    /// authentication, since recovery is a way back into a sign-in.
    pub recovery_label: Option<String>,
    /// What the second step settled on, for the startup log. Present with
    /// authentication.
    pub second_step_label: Option<String>,
    /// The tenants' second-step levels, re-read on a timer so another replica
    /// learns of a level an owner set here.
    pub second_levels: Arc<crate::second_factors::SecondStepLevels>,
    /// The mail channel, when `ORDO_MAIL_KIND` is set. Its outbox table
    /// exists from boot, and `mail.send` drains it.
    pub mail: Option<crate::mail::MailChannel>,
    /// What the startup log prints for the blob tier. `None` is "no store
    /// configured", which is legitimate for a program with no stored blob
    /// field and refused at load for one that has any.
    pub blob_label: Option<String>,
    /// The census line for the version settings as boot read them.
    pub versions_line: String,
    /// The two blob routes' state, when a store is configured.
    pub blobs: Option<ordo_api::blob::BlobState>,
    /// `GET /download`'s state: a person's own download
    /// ([`crate::own_download`]).
    pub download: ordo_api::download::DownloadState,
    /// The resolver the sweep (R3) and the exit ops share.
    pub stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
    /// What the supervisor will run (R3): the live program's routines
    /// (checklist 12a, [`crate::routines::wiring`]), or what a test set with
    /// [`Runtime::with_triggers`]. Empty for a program with no routines.
    pub triggers: TriggerWiring,
    /// The routines in force now, which the `triggers.*` workers read and
    /// the deploy listener switches with the program (no restart).
    pub routines: Arc<crate::routines::LiveRoutines>,
    pub(super) checkpoint_policy: ordo_exec::cadence::LogPolicy,
    pub(super) checkpoint_signer: Option<Arc<ordo_commandlog::Ed25519Signer>>,
    /// This process's identity in `$usage_replica` (17n). Printed at
    /// startup so an operator reading the log can tell replicas apart in
    /// `$usage_replica` without a second lookup.
    pub replica: String,
    /// `usage.flush`'s cadence (17n M1b).
    pub usage_flush: Duration,
    /// `usage.rollup`'s cadence (17n M1c).
    pub usage_rollup: Duration,
    /// The per-space pool resolver `usage.rollup` (M1c) and the sweep (R3)
    /// both walk. A local of `assemble` until M1c needed a caller outside
    /// it able to reach every target, not only the space this process
    /// booted with.
    pub spaces: Arc<crate::spaces::Spaces>,
    /// Backend functions (`POST /fn/<name>`): the serving version's table,
    /// reloaded on every deploy. The wasmtime engine is made on the first
    /// call. Outbound calls go through the egress kernel over
    /// [`Runtime::secrets`]; logs are scrubbed of those secrets' values.
    /// the egress kernel is wired in.
    pub functions: Arc<crate::functions::HostFunctions>,
    /// Brings a tenant's database to the version this node serves
    /// (25i). Shared by the `tenant.catchup` worker and the deploy
    /// listener, which nudges it when this node swaps to a new version.
    pub catchup: Arc<crate::tenant_forward::CatchUp>,
    /// This node's row in `$nodes`: what it serves and whether the tenant
    /// catch-up for it has finished. `ordo apply` waits on it.
    pub node_status: Arc<crate::node_status::NodeStatus>,
    /// The same [`crate::quotas::PgQuotas`] `rt.api.quota` holds, kept as its
    /// concrete type too (17n M2) — `usage.flush`'s [`Worker::run`] needs
    /// [`crate::quotas::PgQuotas::refresh`], which is not part of the
    /// `QuotaGate` trait object `ApiState.quota` erases to. `None` when the
    /// ledger is off, the same posture `usage_flush`/`usage_rollup`'s
    /// workers take.
    pub quotas: Option<Arc<crate::quotas::PgQuotas>>,
    /// The app secrets for backend functions (`plan-backend-functions.md`
    /// §5), bound by the serving program. The function runtime's `fetch` is
    /// [`crate::secrets::fn_fetch`] over this store.
    pub secrets: Arc<crate::secrets::SecretStore>,
}

/// Steps 2–14 of the assembly, over the config struct.
///
/// Four orderings are load-bearing, and a hurried entrypoint reorders all
/// four:
///
/// - **Every environment refusal precedes every dial** — that is
///   [`RuntimeConfig::from_env`]'s job, and it has already run.
/// - **The gate precedes the surface.** Enforced by the type system:
///   `PlatformState::new` takes an `Arc<Deployment>`, `Deployment::boot`
///   takes a `Verified`, and `Verified`'s only constructors run the gate.
///   This function's contribution is to *not* reach for
///   `Deployment::pinned` when the gate is red.
/// - **The drain starts before the door.** The door writes denials into a
///   bounded in-memory recorder that is lost on restart; starting the door
///   first opens a window whose only denials are the ones that get dropped.
/// - **The supervisor starts before the door** (R3), so a write that lands
///   before `drain_listener` has a cursor does not make the first drain
///   walk the whole log.
pub async fn assemble(cfg: RuntimeConfig) -> Result<Runtime, BootRefusal> {
    assemble_program(cfg, ProgramSource::Registry).await
}

/// `ordo dev`'s entry point (`plan-dev-loop.md` D3) — the same assembly,
/// gate included, over a fixture that did not come from the artifact
/// registry and never will (§4.3). Every property [`assemble`] gives a
/// server, this gives `ordo dev`: the gate runs, `Deployment::swap` is the
/// only way in, and a candidate that seals under a different `KeyProvider`
/// is refused exactly as it would be at boot. See
/// [`crate::deploy::verify_embedded`] for the one place this path departs
/// from the registry's — which DDL it gates against, and why.
pub async fn assemble_embedded(
    cfg: RuntimeConfig,
    fixture: ordo_write::Fixture,
) -> Result<Runtime, BootRefusal> {
    assemble_program(cfg, ProgramSource::Embedded(Box::new(fixture))).await
}

/// Where the boot's program comes from — the one fork [`assemble`] and
/// [`assemble_embedded`] share everything around. Boxed: `Registry` carries
/// nothing and a `Fixture` is hundreds of bytes, and every `RuntimeConfig`
/// pairs with exactly one of these, once, at boot — not a hot path worth an
/// unboxed variant for.
enum ProgramSource {
    /// Every server: whatever `ordo apply` last activated.
    Registry,
    /// `ordo dev`, a single-program self-host, the deployment tests: a
    /// fixture that did not come from the registry, gated exactly the same
    /// way (`Verified::from_gate`'s own doc names this caller).
    Embedded(Box<ordo_write::Fixture>),
}

/// The assembly itself, as a list of stages.
///
/// **Boot order is behaviour.** What is opened, checked, refused and logged,
/// and in what order, is observable: a boot refusal names the first thing
/// that failed, several stages write to the control database, and the
/// startup lines have an order people read. Each stage below is the code
/// that ran at that point, moved, and they are called in the order it ran.
async fn assemble_program(
    mut cfg: RuntimeConfig,
    program: ProgramSource,
) -> Result<Runtime, BootRefusal> {
    install_policies(&cfg);
    let metrics = Arc::new(Metrics::new());
    let Pools { pool, store_pool } = open_pools(&cfg, &metrics).await?;
    let Custody {
        warnings,
        recorder,
        keys,
    } = open_custody(&cfg, &pool, &store_pool, &metrics).await?;
    let NodeSettings {
        second_levels,
        credentials,
        credential_labels,
        platform,
    } = read_node_settings(&cfg)?;
    record_connections(&cfg, &pool).await?;
    let LoadedProgram {
        deployment,
        versions_line,
        from_registry,
    } = load_program(&cfg, &pool, &keys, platform, program).await?;
    spawn_release_check(from_registry, &pool, &cfg);
    let RoutedSpaces { witness, spaces } = route_spaces(&cfg, &pool, &deployment, &credentials);
    let boot = Boot {
        pool: &pool,
        store_pool: &store_pool,
        metrics: &metrics,
        keys: &keys,
        recorder: &recorder,
        credentials: &credentials,
        deployment: &deployment,
        spaces: &spaces,
        second_levels: &second_levels,
    };
    let system_space = provision_system_space(&pool, &keys).await?;
    check_blob_need(&cfg, &deployment)?;
    let DoorTables {
        delegations,
        replay,
    } = open_door_tables(&boot).await?;
    record_deployment_owners(&cfg, &boot).await?;
    let SigninSecrets {
        mut human_check,
        mut connections,
        mut oidc_connections,
    } = take_signin_secrets(&mut cfg);
    let auth = match &cfg.auth {
        None => None,
        Some(a) => Some(
            open_signin(
                a,
                &cfg,
                &boot,
                &mut human_check,
                &mut connections,
                &mut oidc_connections,
            )
            .await?,
        ),
    };
    let revocations = auth.as_ref().map(|(_, r)| r.clone());
    let secdrain = start_security_drain(&mut cfg, &boot).await?;
    let AccessEngine { live, access } =
        build_access(&cfg, &boot, &delegations, &revocations, &auth).await?;
    let peer_door = wire_identity_service(&boot, &access, &auth).await?;
    let pg_bus = connect_bus(&boot, &live).await?;
    // A grantee's live read of `std.peer.grant` on this node reads again
    // whenever the door's grants change (step G10), on every path that
    // changes them (`PeerDoor::on_grants_changed`).
    let grant_bus = pg_bus.clone();
    peer_door.on_grants_changed(Arc::new(move || {
        grant_bus.signal_local(crate::peer_ops::GRANT);
    }));
    // Kept as the concrete bus as well: a tenant created after boot lives in
    // a database this bus was not listening to, and the two places that
    // learn of one (the members notification and the access refresh tick)
    // call `refresh` on it.
    let bus: Arc<dyn ordo_api::InvalidationBus> = pg_bus.clone();

    // Layer-1 attestation, when there is a key to sign with. `NoAttestation`
    // is the deliberate way to stand up a door that cannot attest — not an
    // absence, a stated posture.
    let disabled = census(&cfg);
    let security_checkpoint = cfg.security_checkpoint;
    let switches = read_blob_switches(&cfg)?;
    let RuntimeConfig {
        pg,
        addr,
        shutdown_grace,
        space,
        custody: custody_choice,
        token_secret,
        page_key,
        checkpoint,
        apex_domain,
        cors,
        blob,
        exit_bundles,
        import_bundles,
        replica,
        usage_flush,
        usage_rollup,
        sync,
        ..
    } = cfg;
    let Attestation {
        signer_for_workers,
        attest,
    } = attestation(&pool, checkpoint);

    // **Reconciliation at boot** (17aa). Before the drain starts and before
    // anything is served, each space this boot knows the name of has its
    // chain compared against the control database's record of the heads it
    // signed, which a restore of the space's own database cannot roll back.
    //
    // It **answers**; it does not refuse the process. The owner, 2026-09-21:
    // *"the system should not be dependent on the rest of the data designs,
    // deployment space, or tenants"*. A tenant whose chain moved backwards
    // is quarantined by `Spaces` and reported by `/health/ready`, and the
    // deployment keeps serving every other tenant and the control plane —
    // which is also what keeps the door up for `ordo restore --record`, the
    // command that explains the rewind. See [`reconcile_at_boot`] for what
    // this settles on its own and what it will not.
    let reconciled = reconcile_at_boot(&spaces, &space.0).await;

    let BlobTier {
        blob_label,
        blobs,
        stores,
        pipeline,
        buckets,
        blob_door,
    } = mount_blobs(blob, switches, &boot, &access).await?;

    // The platform ops' state, from the runtime's own pieces.
    let recovery_handle: crate::identity_ops::RecoveryHandle = Arc::default();
    let acl = share_acl(&boot, &pg);
    let tenant_origins = load_tenant_origins(&boot).await?;
    let pacer = proxy_pacer(&metrics)?;
    let redeem_hook: crate::credential_ops::RedeemHook = Arc::default();
    let secrets = open_secrets(&boot, &space).await?;
    let wired = Wired {
        boot,
        access: &access,
        space: &space,
        replica: &replica,
        recovery_handle: &recovery_handle,
        redeem_hook: &redeem_hook,
    };
    let platform_ops = platform_ops_for(PlatformWiring {
        metrics: &metrics,
        replica: &replica,
        session_policy: auth.as_ref().and_then(|(a, _)| a.policy.clone()),
        guess_limits: auth.as_ref().map(|(a, _)| a.guess.clone()),
        contact: auth.as_ref().and_then(|(a, _)| a.contact().cloned()),
        console_keys: auth.as_ref().and_then(|(a, _)| a.console_keys().cloned()),
        secrets: &secrets,
        origins: tenant_origins.clone(),
        redeem_hook: redeem_hook.clone(),
        second_levels: &second_levels,
        recovery: recovery_handle.clone(),
        recovery_policy: cfg.recovery.clone(),
        provisioning: cfg.provisioning.clone(),
        acl: Some(acl),
        pool: &pool,
        keys: &keys,
        access: &access,
        delegations: &delegations,
        pools: spaces.pools(),
        spaces: &spaces,
        exit_bundles,
        import_bundles,
        blob_door,
        attest: signer_for_workers.is_some(),
        home: space.clone(),
        stores: stores.clone(),
        pipeline,
        serving: Some(&deployment),
        credentials: &credentials,
        buckets,
        members: Some(
            member_wiring(&boot, &cfg.auth, cfg.token_secret, &access, &revocations).await?,
        ),
        named_owners: crate::first_program::NamedOwners::of(&space.0, &cfg.deployment_owners),
        prune_verifier: prune_verifier(),
    })
    .await?;

    let Split {
        for_signin,
        apply_for_backfills,
    } = split_platform_ops(&platform_ops, &keys);
    let peer_watch = wire_peer_ops(&platform_ops, &peer_door, &boot, &space).await;
    wire_tenant_providers(
        &auth,
        cfg.auth.as_ref(),
        &platform_ops,
        &for_signin.enrolment_ops,
        &keys,
        &space,
    );

    // Ask 38: one predicate for the gate and the usage ledger.
    let exempt = crate::quotas::QuotaExemption::at_home(&space.0);
    let Quotas { quotas, quota_gate } = choose_quota_gate(&metrics, &exempt);
    let public_path = read_public_path(&metrics)?;
    let external_gate = watch_external(&boot)?;
    let external_for_health = external_gate.clone();
    let api = ApiState {
        registry: deployment.handle(),
        executor: dispatch_executor(&boot, &pg, platform_ops, external_gate, &exempt),
        access: access.clone(),
        quota: quota_gate,
        bus,
        replay,
        attest,
        page_key,
        sync,
        live_streams: ordo_api::LiveStreams::new(ordo_api::LiveSettings::from_env()),
        refine_limits: ordo_api::RefineLimits::from_env(),
        public: public_path,
    };

    let platform = platform_state(
        &wired,
        &secdrain,
        external_for_health,
        blob_label.clone(),
        credential_labels,
        warnings.clone(),
    );
    if let Some((state, _)) = &auth {
        wire_signin_routes(&wired, state, for_signin, &cfg.recovery, &cfg.second_factor)?;
    }
    let platform = match &auth {
        Some((state, _)) => platform.with_auth(state.clone()),
        None => platform,
    };

    let NodeTracking {
        catchup,
        node_status,
    } = track_node(&wired, &apply_for_backfills)?;
    let function_slot = crate::routines::FunctionSlot::default();
    let Routines { triggers, routines } = routine_wiring(&boot, &space, &cfg.mail, &function_slot);
    if cfg.mail.is_some() {
        crate::mail::ensure_table(&pool)
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
    }
    let download = own_download(&wired, &cfg.delegable);
    let function_parts = prepare_functions(&boot, &secrets, &blobs)?;
    // A function's blocked outbound calls go to the one security log.
    let functions_stream = access.recorder.clone();
    Ok(Runtime {
        mail: cfg.mail.clone(),
        custody_label: custody_choice.label(),
        warnings,
        auth_label: auth_label(cfg.auth.as_ref()),
        recovery_label: cfg.auth.as_ref().map(|_| cfg.recovery.describe()),
        second_step_label: cfg.auth.as_ref().map(|_| cfg.second_factor.describe()),
        second_levels: second_levels.clone(),
        passkey_label: passkey_label(cfg.auth.as_ref()),
        apex_domain,
        cors,
        tenant_origins,
        pacer,
        cfg_addr: addr,
        shutdown_grace,
        space,
        system_space,
        deployment_owners: cfg.deployment_owners.clone(),
        pg,
        witness,
        reconciled,
        pool,
        keys,
        credentials,
        deployment,
        access,
        metrics,
        api,
        platform,
        secdrain,
        security_checkpoint,
        token_secret,
        delegations,
        pg_bus,
        peer_watch,
        disabled,
        blob_label,
        versions_line,
        blobs,
        download,
        stores,
        triggers,
        routines,
        checkpoint_policy: ordo_exec::cadence::LogPolicy::for_pruning().map_err(|e| {
            BootRefusal::Invalid {
                var: e.name,
                detail: e.detail,
            }
        })?,
        checkpoint_signer: signer_for_workers,
        replica,
        usage_flush,
        usage_rollup,
        catchup,
        node_status,
        functions: {
            let functions = build_functions(
                function_parts,
                &spaces,
                &apply_for_backfills,
                functions_stream,
            );
            // Triggered functions run here (increment 5).
            let _ = function_slot.set(functions.clone());
            functions
        },
        spaces,
        quotas,
        secrets,
    })
}

// ── the stages of `assemble_program`, in the order it calls them ─────────

/// What most stages read, gathered once the spaces are routed. References
/// only: every value here is owned by `assemble_program` and moved into the
/// `Runtime` at the end.
#[derive(Clone, Copy)]
struct Boot<'a> {
    pool: &'a Pool,
    store_pool: &'a Pool,
    metrics: &'a Arc<Metrics>,
    keys: &'a Arc<dyn KeyProvider>,
    recorder: &'a Arc<ordo_secevent::Recorder>,
    credentials: &'a Arc<dyn ordo_exec::route::DbCredentials>,
    deployment: &'a Arc<Deployment>,
    spaces: &'a Arc<crate::spaces::Spaces>,
    second_levels: &'a Arc<crate::second_factors::SecondStepLevels>,
}

/// What the stages after the configuration is taken apart read: [`Boot`],
/// the access engine, the home space, and the handles the platform ops and
/// the sign-in routes share.
#[derive(Clone, Copy)]
struct Wired<'a> {
    boot: Boot<'a>,
    access: &'a Arc<SwappableAccess>,
    space: &'a SpaceId,
    replica: &'a String,
    recovery_handle: &'a crate::identity_ops::RecoveryHandle,
    redeem_hook: &'a crate::credential_ops::RedeemHook,
}

/// The sign-in state and the deny list every caller holds.
type Signin = (
    Arc<crate::auth::AuthState>,
    Arc<dyn ordo_identity::session::SessionRevocations>,
);

/// The process-wide policies every door this process builds reads.
fn install_policies(cfg: &RuntimeConfig) {
    // Before any engine is built: every door this process ever builds reads
    // the same presence policy.
    crate::presence::install(cfg.presence.clone());
    // The level the account routes read for the touches outside the door
    // (`security_level`): a second factor's change.
    crate::security_level::install(cfg.presence.level());
    // Whose two-step claims count as presence (`plan-auth-federated.md`
    // §8.2): every OIDC connection at its setting, `off` unless named. The
    // tenants' choices are read into it once their table exists.
    crate::presence::install_upstream(Arc::new(crate::presence::acceptance(
        cfg.auth.iter().flat_map(|a| a.oidc.iter()),
        &cfg.space.0,
    )));
    crate::pause::install(cfg.pausing.clone());
    crate::revoked_moves::install(cfg.version_moves.clone());
    crate::delegable::install(cfg.delegable.clone());
    crate::access_template::install(cfg.access_template.clone());
}

/// The control pool and the store pool.
struct Pools {
    pool: Pool,
    store_pool: Pool,
}

/// Step 3: dial the control pool and the store pool, and make the
/// platform's own tables.
async fn open_pools(cfg: &RuntimeConfig, metrics: &Arc<Metrics>) -> Result<Pools, BootRefusal> {
    // 3 — the pool. Dials every connection, so a bad config fails here
    // rather than on the first request.
    let pool = Pool::connect(cfg.pg.clone())
        .await
        .map_err(|e| connect_refusal(&e.to_string(), &cfg.pg.host, cfg.pg.port))?;
    pool.ensure_platform_tables()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;

    // **One connection for the three stores that each used to dial their
    // own.** The keystore, the credential store and the principal
    // directory are each serialised through a single job loop, so between
    // them they can never use more than one connection at a time. Three
    // was three sockets held for one consumer's worth of work, and a
    // deployment now holds two fewer.
    //
    // **Separate from `pool`, and that part is a rule rather than a
    // preference.** A request checks out a `TxConn` and, while still
    // holding it, reaches the keystore to unwrap a data key
    // (`ordo_exec::sealed`). A store drawing from the request pool would
    // be a task holding one permit and waiting for a second from the same
    // pool of N; at N concurrent requests every permit is held by a waiter
    // and nothing finishes. `acquire_timeout` turns that into `Saturated`
    // for everyone, which is load-triggered and gets worse as the pool
    // grows.
    //
    // **More than one connection since 2026-10-24.** It was one, to save
    // sockets, when it served three stores. It now serves about a dozen,
    // and one commit that waited 2 s on its WAL fsync turned every other
    // sign-in store away as `server_busy` (board task
    // `store-pool-held-blocks-signin`). Each store still runs one statement
    // at a time through its own job loop, and each call is one autocommitted
    // statement whose caller waits for the commit, so a second connection
    // changes no store's ordering. See [`store_pool_config`] for the size
    // and the wait.
    let store_pool = Pool::connect(store_pool_config(
        &|k: &str| std::env::var(k).ok(),
        &cfg.pg,
    )?)
    .await
    .map_err(|e| connect_refusal(&e.to_string(), &cfg.pg.host, cfg.pg.port))?;
    // Every sign-in depends on this pool. When a store is turned
    // away as busy, the log names the store holding it, for how long, and
    // whether it is dialling or holding it (board task
    // `store-pool-held-blocks-signin`: in CI it stayed held for about 2
    // minutes and nothing said by whom).
    //
    // Once per incident (at most once a minute) it also logs Postgres's own
    // view: this deployment's backends, what each waits on and who blocks
    // it, and the locks waited for, taken through a connection of its own
    // on a thread of its own (`ordo_exec::incident`). The holder line says
    // which store; this says whether its statement waits on a lock or was
    // answered and not read. `ORDO_PG_BUSY_SNAPSHOT=off` turns it off.
    let snapshot = ordo_exec::incident::snapshot_enabled(
        std::env::var(ordo_exec::incident::SNAPSHOT_ENV)
            .ok()
            .as_deref(),
    )
    .unwrap_or(true);
    let gate = Arc::new(ordo_exec::incident::Every::new(
        ordo_exec::incident::SNAPSHOT_EVERY,
    ));
    let control = store_pool.config();
    let app = ordo_exec::incident::application_name("store pool");
    store_pool.track_holders(
        "store pool",
        Arc::new(move |pool, refused, holders| {
            eprintln!("{}", ordo_exec::holders::describe(pool, refused, holders));
            if snapshot && gate.due() {
                ordo_exec::incident::spawn_snapshot(control.clone(), Some(app.clone()), |block| {
                    eprintln!("{block}")
                });
            }
        }),
    );
    // 17n M2: `$quotas`, always — an operator may run `ordo quota set`
    // before ever setting `ORDO_USAGE_LEDGER`, and a table that only
    // appeared once metering was on would make that ordinary sequencing
    // fail with a missing-relation error instead of a clear refusal.
    crate::quotas::ensure_table(&pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // 17aa piece 3: `$spaces`, always, for `$quotas`' reason one tier over.
    // It is created here rather than by the first `std.space.create`
    // because a table created by the act it records is a table that does
    // not exist when the act fails, and the first thing an operator does
    // after a failed create is go looking for the row.
    crate::tenants::ensure_table(&pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let pool = pool.observing(metrics.clone());
    Ok(Pools { pool, store_pool })
}

/// What custody settles on.
struct Custody {
    warnings: Vec<crate::tightened::Tightened>,
    recorder: Arc<ordo_secevent::Recorder>,
    keys: Arc<dyn KeyProvider>,
}

/// Step 5: custody, after the tightened settings are settled.
async fn open_custody(
    cfg: &RuntimeConfig,
    pool: &Pool,
    store_pool: &Pool,
    metrics: &Arc<Metrics>,
) -> Result<Custody, BootRefusal> {
    // 5 — custody.
    //
    // The custody table first, for the reason the registry's `ensure_tables`
    // moved here on 2026-09-19 and in the same place: `PgKeyStore::open`
    // reads `$keycustody`, a database nobody has run `ordo keys init`
    // against does not have it, and that is the database a first deployment
    // is pointed at. Creating the table is not minting custody: an empty
    // `$keycustody` grants nothing, and `LocalKeyProvider::release` still
    // refuses a space with no SMK in it, so the rule that a tenant is
    // never provisioned as a boot side effect is untouched by this line.
    ordo_exec::keystore::ensure_tables(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // Owner, 2026-11-02: a setting this release tightened refuses a new
    // deployment and warns a running one. Here, after the dial and before
    // custody mints the system space's key, so a refused deployment holds
    // no key afterwards and a running one is told apart by the keys it has.
    let warnings = crate::tightened::settle_on(&cfg.tightened, pool).await?;
    // The security recorder is made here, ahead of the custody that records
    // each release into it, the auth state that writes to it, and the drain
    // and door that read it: one recorder, so a key release, a refusal at
    // `/auth/complete` and a denial at the door are one stream.
    // `ORDO_SECLOG_COLLAPSE_SECS`: the quiet gap after which a run of
    // repeated events closes into one entry, 60 s unset, 10 s to 1 h.
    // `ORDO_SECLOG_COLLAPSE_MAX_SECS`: the longest one entry stays open
    // under a steady stream, 600 s unset, 60 s to 24 h.
    let window = ordo_secevent::window_secs_from(
        std::env::var(ordo_secevent::WINDOW_SECS_ENV)
            .ok()
            .as_deref(),
    )
    .map_err(|detail| BootRefusal::Invalid {
        var: ordo_secevent::WINDOW_SECS_ENV,
        detail,
    })?;
    let max_open = ordo_secevent::max_open_secs_from(
        std::env::var(ordo_secevent::MAX_OPEN_SECS_ENV)
            .ok()
            .as_deref(),
    )
    .map_err(|detail| BootRefusal::Invalid {
        var: ordo_secevent::MAX_OPEN_SECS_ENV,
        detail,
    })?;
    let recorder: Arc<ordo_secevent::Recorder> = Arc::new(ordo_secevent::Recorder::new(
        ordo_secevent::Collapser::with_max_open(window, max_open, ordo_secevent::DEFAULT_CAP),
    ));
    // 25ab (`key-release-unrecorded`): every holder of the keys below takes
    // a copy of this one metered handle, so each release is counted on
    // `ordo_key_release_total` and recorded as `KeyReleased` in the stream
    // of the space it was released for. The release-breadth alert reads
    // that counter. Wrapped once, here, and nowhere else in the runtime.
    let keys = meter_custody(build_custody(cfg, store_pool.clone())?, metrics, &recorder);
    Ok(Custody {
        warnings,
        recorder,
        keys,
    })
}

/// What configuration decides before the program loads.
struct NodeSettings {
    second_levels: Arc<crate::second_factors::SecondStepLevels>,
    credentials: Arc<dyn ordo_exec::route::DbCredentials>,
    credential_labels: Vec<String>,
    platform: Vec<ordo_api::OpSpec>,
}

/// The second-step levels, the tenant credentials, and the platform ops
/// this node serves, with the bundle directories they need.
fn read_node_settings(cfg: &RuntimeConfig) -> Result<NodeSettings, BootRefusal> {
    // What each tenant requires of a session's second step, held once and
    // shared by the door, the sign-in gate and the admission op, so a level an
    // owner sets is the level the next request meets.
    let second_levels = Arc::new(
        crate::second_factors::SecondStepLevels::new(cfg.second_factor.mode)
            .with_upstream(crate::presence::upstream()),
    );

    // The tenant credential provider (18d T3, 18e U4), built once here and
    // reused by every door rebuild and by the resolver. `$deployment`
    // answers with the password this deployment already holds, so a
    // deployment that configured no credentials directory still reaches
    // every tenant database on its own cluster. See [`tenant_credentials`].
    let credentials = tenant_credentials(cfg.credentials.clone(), cfg.pg.password.clone());
    // Read from the concrete type, before it is erased above: names only,
    // for `/health/ready` (§9.7 C-M3). An empty list for a deployment that
    // configured no provider, which is every deployment before this field
    // existed and remains a legitimate answer.
    let credential_labels: Vec<String> = cfg
        .credentials
        .as_ref()
        .map(|dir| dir.labels())
        .unwrap_or_default();

    // The platform ops this node serves, decided by configuration before
    // the load so the boot can vet the program against them.
    let platform = platform_specs(
        cfg.exit_bundles.is_some(),
        cfg.import_bundles.is_some(),
        cfg.checkpoint.is_some(),
        buckets_wired(cfg),
    );
    if let Some(dir) = &cfg.exit_bundles {
        std::fs::create_dir_all(dir).map_err(|e| BootRefusal::Invalid {
            var: "ORDO_EXIT_BUNDLE_DIR",
            detail: format!("`{}` could not be created: {e}", dir.display()),
        })?;
    }
    // **Checked, not created**, which is the opposite of the line above and
    // for the reason that separates an output from an input: creating an
    // export directory makes a deployment that can be left, and creating
    // an import directory makes an empty one whose first `bundle_unknown`
    // an operator would have to debug from the outside. A staging root the
    // operator has not put there is a configuration error, and the boot is
    // where a configuration error is cheapest to say.
    if let Some(dir) = &cfg.import_bundles {
        if !dir.is_dir() {
            return Err(BootRefusal::Invalid {
                var: "ORDO_IMPORT_BUNDLE_DIR",
                detail: format!(
                    "`{}` is not a directory; a bundle is staged there before it is \
                     imported, so this deployment would register an import op with \
                     nowhere to read from",
                    dir.display()
                ),
            });
        }
    }
    Ok(NodeSettings {
        second_levels,
        credentials,
        credential_labels,
        platform,
    })
}

/// The connections' fingerprints, recorded before the program loads.
async fn record_connections(cfg: &RuntimeConfig, pool: &Pool) -> Result<(), BootRefusal> {
    // A connection keeps its endpoints for life under its name (§3.5): a
    // boot that finds them changed refuses. Recorded before the program
    // loads.
    if let Some(a) = cfg.auth.as_ref() {
        let fingerprints = a
            .oauth2
            .iter()
            .map(|c| (c.name.clone(), "oauth2", c.fingerprint()))
            .chain(
                a.oidc
                    .iter()
                    .map(|c| (c.name.clone(), "oidc", c.fingerprint())),
            );
        for (name, kind, fingerprint) in fingerprints {
            crate::federation::ensure_fingerprint(pool, &name, kind, &fingerprint, now_secs())
                .await
                .map_err(|detail| BootRefusal::Invalid {
                    var: "ORDO_AUTH_METHODS",
                    detail,
                })?;
        }
    }
    Ok(())
}

/// The program this boot serves.
struct LoadedProgram {
    deployment: Arc<Deployment>,
    versions_line: String,
    from_registry: bool,
}

/// Steps 6 and 7: the version settings, then the program.
async fn load_program(
    cfg: &RuntimeConfig,
    pool: &Pool,
    keys: &Arc<dyn KeyProvider>,
    platform: Vec<ordo_api::OpSpec>,
    program: ProgramSource,
) -> Result<LoadedProgram, BootRefusal> {
    // 6/7 — load the program, and assert it seals through the provider
    // this binary built. R2a's `verify_candidate`/`verify_embedded` assert
    // the same thing; two independent mechanisms agreeing is the
    // arrangement the sealed-handle scoping already uses.
    // The registry's own tables, before it is read. A database nobody has
    // run `ordo apply` against has none, and the binary must boot there
    // into the no-program state rather than die on a missing relation:
    // that is the database the first deploy is made to.
    //
    // Then the pins (`plan-versions.md` §1.3): a tenant made before pins
    // existed is pinned to the active version.
    let versions = crate::versions::Versions::on(pool);
    versions
        .ensure()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // The version settings live in Ordo (owner, 2026-11-05). A value still
    // in the environment is stored once and then ignored, and the stored
    // ones are checked: each problem is logged, never refused, because an
    // upgrade never stops a running deployment (owner, 2026-11-02). A
    // change is checked when it is made.
    for line in versions.adopt_env(now_secs()).await {
        eprintln!("{line}");
    }
    for line in versions.settings_problems().await {
        eprintln!("{line}");
    }
    let versions_line = match versions.settings().await {
        Ok(s) => s.describe(),
        Err(e) => format!("the version settings were not read ({e})"),
    };
    versions
        .backfill(crate::versions::SYSTEM_ACTOR, now_secs())
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let from_registry = matches!(program, ProgramSource::Registry);
    let deployment = match program {
        ProgramSource::Registry => {
            match deploy::load_active(pool, &cfg.pg, keys.clone(), cfg.space.clone()).await {
                Ok(verified) => {
                    if !verified.custody_is(keys) {
                        return Err(BootRefusal::CustodyMismatch);
                    }
                    // Refuses a program that compiled a reserved
                    // `std.space.*` name, rather than letting either side
                    // shadow the other.
                    crate::platform_ops::boot_with_platform_ops(verified, platform)
                        .map_err(BootRefusal::Load)?
                }
                // Not a boot failure. A database nobody has run `ordo apply`
                // against yet is a deployment waiting for one, and refusing
                // here would make the ordinary first deploy impossible.
                Err(LoadRefusal::NoActiveVersion) => crate::platform_ops::empty_with_platform_ops(
                    cfg.space.clone(),
                    pool.clone(),
                    keys.clone(),
                    platform,
                )
                .map_err(BootRefusal::Load)?,
                // **A release that no longer loads the active version**
                // (`plan-versions.md` §2.8, increment 6). The boot goes on
                // with no program serving: the active version's tenants
                // are closed until they move, every tenant pinned to
                // another version is served it, and the control plane
                // serves (owner, 2026-11-06: an upgrade must not stop a
                // running deployment). The release check names them.
                Err(e) if crate::release_check::closes_only_its_tenants(&e) => {
                    eprintln!(
                        "ordo-host: the active version is not served under Ordo {}, so its \
                         tenants are closed until they move; every other tenant serves: {e}",
                        crate::release_check::release()
                    );
                    let d = crate::platform_ops::empty_with_platform_ops(
                        cfg.space.clone(),
                        pool.clone(),
                        keys.clone(),
                        platform,
                    )
                    .map_err(BootRefusal::Load)?;
                    d.follow(versions.active_version().await.ok().flatten());
                    d
                }
                Err(other) => return Err(BootRefusal::Load(other)),
            }
        }
        ProgramSource::Embedded(fixture) => {
            // "dev-boot": distinct from every content-derived label
            // `ordo dev`'s own save loop mints afterward (`dev.rs`'s
            // `dev_version` hex-encodes a digest, and "boot" is not valid
            // hex), so the first save-triggered swap is never mistaken for
            // `AlreadyServing` against this one.
            let verified = deploy::verify_embedded(
                *fixture,
                pool,
                &cfg.pg,
                keys.clone(),
                cfg.space.clone(),
                "dev-boot",
            )
            .await
            .map_err(BootRefusal::Load)?;
            // Custody is asserted a second time inside `verify_embedded`
            // itself (by identity, not by type name) — this arm has no
            // separate check to duplicate, unlike the registry arm above,
            // because there is no path here that could hand back a
            // candidate `verify_embedded` did not already build `keys`
            // into.
            crate::platform_ops::boot_with_platform_ops(verified, platform)
                .map_err(BootRefusal::Load)?
        }
    };
    Ok(LoadedProgram {
        deployment,
        versions_line,
        from_registry,
    })
}

/// The release check, in the background, for a registry boot.
fn spawn_release_check(from_registry: bool, pool: &Pool, cfg: &RuntimeConfig) {
    // **The release check at the first boot of a release** (§2.8, R3). In
    // the background: it only logs and records, and never holds the boot.
    // A failing version's tenants are closed by its own load refusal.
    if from_registry {
        let (check_pool, check_cfg) = (pool.clone(), cfg.pg.clone());
        tokio::spawn(async move {
            for line in crate::release_check::at_boot(&check_pool, &check_cfg, now_secs()).await {
                eprintln!("{line}");
            }
        });
    }
}

/// The one resolver and the spaces it routes.
struct RoutedSpaces {
    witness: ordo_exec::witness::Witness,
    spaces: Arc<crate::spaces::Spaces>,
}

/// The resolver, built once, and the spaces over it.
fn route_spaces(
    cfg: &RuntimeConfig,
    pool: &Pool,
    deployment: &Arc<Deployment>,
    credentials: &Arc<dyn ordo_exec::route::DbCredentials>,
) -> RoutedSpaces {
    // **The resolver, built here and built once** (18d T2).
    //
    // It used to be built at the far end of this function, after the
    // replay cache, the security drain and the door had each constructed a
    // `SinglePool` of their own. Four resolvers over one deployment is
    // four answers to "which database are this space's rows in", and they
    // agree only for as long as every space is on the default pool. The
    // moment one is attached elsewhere, whichever surface still holds its
    // own resolver reads the wrong database and does so silently, because
    // a pool that answers is indistinguishable from a pool that answers
    // correctly.
    //
    // So it moves to the top, directly behind the deployment it resolves
    // for, and everything below is handed `spaces.pools()`. The ordering
    // is forced rather than chosen: the replay cache is constructed well
    // before the door, so the resolver has to exist before the cache, and
    // the only thing it needs is the deployment and a pool, both of which
    // are in hand here.
    //
    // Built with the witness rather than through `Spaces::new`, so the
    // handle the boot reconciliation uses is the handle every `resolve`
    // uses: one record, read the same way at both sites.
    let witness = ordo_exec::witness::Witness::new(pool.clone());
    // **Every space is resolved through `$spacedb`** (ruled 2026-09-25,
    // 2026-10-06). A tenant has a row there naming its own database; a
    // space with no row, which is the deployment's own system space,
    // resolves to the default, the control database this deployment
    // booted with.
    //
    // The control pool and the default pool are the same handle here and
    // are passed separately because they are not the same *question*: the
    // control pool is where `$spacedb` is read from, and the default is
    // where a space with no row is served from. A deployment that later
    // moves its control plane changes one without changing the other.
    let resolver: Arc<dyn ordo_exec::route::PoolResolver> =
        Arc::new(ordo_exec::route::AttachedPools::new(
            pool.clone(),
            deployment.current().exec.pool.clone(),
            cfg.pg.clone(),
            credentials.clone(),
        ));
    let spaces = crate::spaces::Spaces::routed(deployment.clone(), resolver, witness.clone());
    spaces.set_pause_answers(cfg.pausing.answers().clone());
    RoutedSpaces { witness, spaces }
}

/// 17v: the system space.
async fn provision_system_space(
    pool: &Pool,
    keys: &Arc<dyn KeyProvider>,
) -> Result<crate::provision::SystemSpace, BootRefusal> {
    // 17v: the system space, after the program and before the door.
    //
    // **After the program**, because the founding member row goes into
    // `members`, which a program's DDL creates: on a database an `ordo
    // apply` has already reached, this boot writes the row; on an empty one
    // it mints custody and says so. **Before the door**, because the access
    // engine is built from `members` a few dozen lines below, so a system
    // space created by this boot is a space *this* boot serves rather than
    // the next one.
    let system_space = crate::provision::ensure_system_space(pool, keys.as_ref())
        .await
        .map_err(BootRefusal::SystemSpace)?;
    Ok(system_space)
}

/// Whether the program needs a blob store this deployment did not name.
fn check_blob_need(cfg: &RuntimeConfig, deployment: &Arc<Deployment>) -> Result<(), BootRefusal> {
    // The one refusal that follows the dial, and it is forced: whether a
    // blob store is *needed* is a property of the deployed program, which
    // lives in the database. `blob_from_env` already refused a malformed
    // `ORDO_BLOB_STORE` before the dial, so a typo is still fast; what is
    // decided here is necessity.
    if let Some(field) = blob_needed(&deployment.current().fixture.schema) {
        if cfg.blob.is_none() {
            return Err(BootRefusal::Missing {
                setting: crate::settings_needed::BLOB_STORE,
                why: format!(
                    "this program declares `{field}` as a stored blob, so the door has a \
                     file route with nowhere to put the bytes (s3 | fs:<path>)"
                ),
            });
        }
    }
    Ok(())
}

/// The door's own tables.
struct DoorTables {
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    replay: Arc<crate::replay::PgReplayCache>,
}

/// The delegation registry and the replay cache, with their tables.
async fn open_door_tables(boot: &Boot<'_>) -> Result<DoorTables, BootRefusal> {
    let Boot {
        pool, keys, spaces, ..
    } = *boot;
    // The tables the door's own state lives in. Idempotent, and the
    // deployment's rather than the operator's: these carry no program.
    let delegations = Arc::new(crate::delegation::PgDelegationRegistry::new(pool.clone()));
    delegations
        .ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // T2: the one resolver, not a `SinglePool` of its own. The idempotency
    // record for a call in an attached tenant belongs in that tenant's
    // database beside the rows the call wrote, and a cache resolving
    // through its own pool would put it in the control database instead.
    // A replayed key would then find no record and re-execute the write.
    let replay = Arc::new(crate::replay::PgReplayCache::routed(
        spaces.pools().clone(),
        keys.clone(),
    ));
    replay
        .ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    Ok(DoorTables {
        delegations,
        replay,
    })
}

/// P0: the deployment owners the environment names.
async fn record_deployment_owners(cfg: &RuntimeConfig, boot: &Boot<'_>) -> Result<(), BootRefusal> {
    let Boot {
        pool,
        keys,
        recorder,
        ..
    } = *boot;
    // P0: the deployment owners the environment names, after the system
    // space and before the door reads `members`, so this boot serves them.
    // A failure is a refusal: a deployment that was told who owns it and
    // cannot write that down must not come up ownerless and look healthy.
    report_deployment_owners(
        crate::provision::ensure_deployment_owners(
            pool,
            keys.as_ref(),
            &cfg.space.0,
            &cfg.deployment_owners,
            Some(recorder.as_ref()),
            now_secs(),
        )
        .await
        .map_err(BootRefusal::SystemSpace)?,
        &cfg.space.0,
    );
    Ok(())
}

/// What leaves the configuration because it holds a secret.
struct SigninSecrets {
    human_check: Option<crate::auth::human::HumanCheck>,
    connections: std::collections::BTreeMap<String, ordo_identity::oauth2::OAuth2Connection>,
    oidc_connections: std::collections::BTreeMap<String, ordo_identity::oidc::OidcConnection>,
}

/// The human check and the outside connections, taken out of `cfg`.
fn take_signin_secrets(cfg: &mut RuntimeConfig) -> SigninSecrets {
    // The human check leaves the same way: it holds a secret.
    let human_check = cfg.auth.as_mut().and_then(|a| a.human_check.take());
    // The connections leave the configuration here, because each holds a
    // client secret that is not `Clone` and goes into exactly one provider.
    let connections: std::collections::BTreeMap<String, ordo_identity::oauth2::OAuth2Connection> =
        cfg.auth
            .as_mut()
            .map(|a| std::mem::take(&mut a.oauth2))
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect();
    let oidc_connections: std::collections::BTreeMap<String, ordo_identity::oidc::OidcConnection> =
        cfg.auth
            .as_mut()
            .map(|a| std::mem::take(&mut a.oidc))
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect();
    SigninSecrets {
        human_check,
        connections,
        oidc_connections,
    }
}

/// Authentication: the sign-in stores, the providers, and the state the
/// sign-in routes run.
async fn open_signin(
    a: &AuthConfig,
    cfg: &RuntimeConfig,
    boot: &Boot<'_>,
    human_check: &mut Option<crate::auth::human::HumanCheck>,
    connections: &mut std::collections::BTreeMap<String, ordo_identity::oauth2::OAuth2Connection>,
    oidc_connections: &mut std::collections::BTreeMap<String, ordo_identity::oidc::OidcConnection>,
) -> Result<Signin, BootRefusal> {
    // ── authentication: the credential store and the session deny list ──
    //
    // Built before the door, because the door takes the deny list. Both
    // tables are the deployment's rather than the operator's, like
    // `$delegation` above: an empty credential table is a deployment where
    // nobody has signed up yet, which is the ordinary first minute of one.
    //
    // **No fallback.** If the operator asked for authentication and either
    // store cannot be opened, the boot refuses. Falling back to the
    // in-memory pair would be a deployment that authenticates people until
    // it restarts and then silently has no accounts, which is the exact
    // failure this increment exists to remove.
    let Boot {
        pool,
        store_pool,
        recorder,
        ..
    } = *boot;
    ensure_signin_tables(a, pool).await?;
    let stores = open_signin_stores(boot).await?;
    let Providers {
        registry,
        passkey,
        oauth2,
        oidc,
        email,
    } = register_providers(a, cfg, boot, &stores, connections, oidc_connections)?;
    let SigninStores {
        ceremonies,
        pg_revocations,
        guess_layers,
        renewals,
        revocations,
        directory_store,
        ..
    } = stores;
    let directory = ordo_identity::directory::Directory::with_store(
        if a.auto_onboard {
            ordo_identity::Provisioning::AutoOnboard
        } else {
            ordo_identity::Provisioning::InviteOnly
        },
        directory_store.clone(),
    );
    let mut state = crate::auth::AuthState::new(
        registry,
        directory,
        // **The same key the door verifies with**, derived from the
        // same secret rather than read from the environment a
        // second time. A deployment that mints under one key and
        // verifies under another authenticates nobody and does it
        // silently.
        ordo_identity::TokenKey::from_secret(&cfg.token_secret),
    )
    .with_revocations(revocations.clone())
    .with_recorder(recorder.clone())
    .with_ceremonies(ceremonies)
    .with_session_store(pg_revocations)
    .with_session_lifetime(a.session_secs, a.session_max_secs)
    .with_remember(crate::renewal::Remember {
        store: renewals,
        config: a.remember,
        app_origins: cfg.cors.clone(),
    })
    .with_policy(Arc::new(
        crate::session_policy::SessionPolicies::on_pool(a.session_layers, pool.clone())
            .with_home(cfg.space.0.clone())
            .with_stream(recorder.clone()),
    ))
    .with_guess_limits(Arc::new(
        crate::guess_limits::GuessLimits::on_pool(guess_layers, pool.clone())
            .with_home(cfg.space.0.clone())
            .with_stream(recorder.clone()),
    ))
    .with_handoff(a.returns.clone(), a.handoff_secs)
    .with_linking(a.linking);
    state.methods_max_age = a.methods_max_age;
    let mut state = match passkey {
        Some(p) => state.with_passkey(p),
        None => state,
    };
    for p in oauth2 {
        state = state.with_oauth2(p);
    }
    for p in oidc {
        state = state.with_oidc(p);
    }
    if let Some(p) = email {
        state = state.with_email(p);
    }
    let state = admit_guests(state, a, pool, human_check).await?;
    let state = state.with_identity_attrs(Arc::new(
        crate::federation::PgIdentityAttrs::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.0.to_string()))?,
    ));
    let contact = contact_emails(a, cfg, boot, &state, &directory_store)?;
    let state = Arc::new(state);
    state.wire_contact(Arc::new(contact));
    wire_console_keys(&state, a, cfg, pool).await?;
    Ok((state, revocations))
}

/// The sign-in tables, made before any sign-in store opens.
async fn ensure_signin_tables(a: &AuthConfig, pool: &Pool) -> Result<(), BootRefusal> {
    crate::credentials::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::sessions::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::principal_directory::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::passkeys::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::ceremonies::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::recovery::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::recovery_codes::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::second_factor_store::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::federation::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::contact_email::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    if a.contact_codes.is_some() {
        crate::mail::ensure_table(pool)
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        crate::email_code::ensure_table(pool)
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
    }
    Ok(())
}

/// The sign-in stores over the store pool, and the deny list.
struct SigninStores {
    ceremonies: Arc<dyn ordo_identity::CeremonyStore>,
    store: Arc<dyn ordo_identity::CredentialStore>,
    pg_revocations: Arc<crate::sessions::PgSessionRevocations>,
    guess_layers: crate::guess_limits::Deployment,
    renewals: Arc<dyn crate::renewal::RenewalStore>,
    revocations: Arc<dyn ordo_identity::session::SessionRevocations>,
    directory_store: Arc<dyn ordo_identity::DirectoryStore>,
}

/// Opens the sign-in stores, the renewals and the password slowdown.
async fn open_signin_stores(boot: &Boot<'_>) -> Result<SigninStores, BootRefusal> {
    let Boot {
        pool, store_pool, ..
    } = *boot;
    // The connections' fingerprints were recorded before the
    // program loaded (above, §3.5).
    let ceremonies: Arc<dyn ordo_identity::CeremonyStore> = Arc::new(
        crate::ceremonies::PgCeremonyStore::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    let store: Arc<dyn ordo_identity::CredentialStore> = Arc::new(
        crate::credentials::PgCredentialStore::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    let pg_revocations = Arc::new(
        crate::sessions::PgSessionRevocations::open(pool.clone())
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    // Renewals end with the session they belong to: the deny list
    // every caller holds is wrapped once, here ([`crate::renewal`]).
    crate::renewal::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    crate::session_policy::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    // The password slowdown: its layers and the count every node
    // shares ([`crate::guess_limits`]).
    crate::guess_limits::ensure_table(pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let guess_layers = crate::guess_limits::Deployment::from_env()
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let renewals: Arc<dyn crate::renewal::RenewalStore> =
        Arc::new(crate::renewal::PgRenewals::new(pool.clone()));
    let revocations: Arc<dyn ordo_identity::session::SessionRevocations> = Arc::new(
        crate::renewal::RenewingRevocations::new(pg_revocations.clone(), renewals.clone()),
    );
    let directory_store: Arc<dyn ordo_identity::DirectoryStore> = Arc::new(
        crate::principal_directory::PgDirectoryStore::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    Ok(SigninStores {
        ceremonies,
        store,
        pg_revocations,
        guess_layers,
        renewals,
        revocations,
        directory_store,
    })
}

/// The registered sign-in methods, and the providers the state is told of.
struct Providers {
    registry: ordo_identity::ProviderRegistry,
    passkey: Option<Arc<ordo_identity::PasskeyProvider>>,
    oauth2: Vec<Arc<ordo_identity::oauth2::OAuth2Provider>>,
    oidc: Vec<Arc<ordo_identity::oidc::OidcProvider>>,
    email: Option<Arc<crate::email_code::EmailCodeProvider>>,
}

/// One provider per configured method, then the guest's `resume`.
fn register_providers(
    a: &AuthConfig,
    cfg: &RuntimeConfig,
    boot: &Boot<'_>,
    stores: &SigninStores,
    connections: &mut std::collections::BTreeMap<String, ordo_identity::oauth2::OAuth2Connection>,
    oidc_connections: &mut std::collections::BTreeMap<String, ordo_identity::oidc::OidcConnection>,
) -> Result<Providers, BootRefusal> {
    let Boot {
        store_pool,
        recorder,
        ..
    } = *boot;
    let SigninStores {
        ceremonies,
        store,
        directory_store,
        ..
    } = stores;
    let mut registry = ordo_identity::ProviderRegistry::new();
    let mut passkey: Option<Arc<ordo_identity::PasskeyProvider>> = None;
    let mut oauth2: Vec<Arc<ordo_identity::oauth2::OAuth2Provider>> = Vec::new();
    let mut oidc: Vec<Arc<ordo_identity::oidc::OidcProvider>> = Vec::new();
    let mut email: Option<Arc<crate::email_code::EmailCodeProvider>> = None;
    for method in &a.methods {
        // `auth_from_env` already refused anything but these two, so
        // the refusal lives where an operator meets it rather than
        // here.
        let provider: Box<dyn ordo_identity::AuthProvider> = match method.as_str() {
            "password" => Box::new(
                ordo_identity::LocalPasswordProvider::with_store(
                    // The real profile, never `weak_for_tests`: this
                    // is the one construction a deployment reaches.
                    ordo_identity::Argon2idHasher::new(),
                    store.clone(),
                )
                .with_pending_max(a.password_pending_max as usize),
            ),
            "passkey" => {
                let rp = a
                    .relying_party
                    .clone()
                    .expect("auth_from_env builds a relying party for passkey");
                let keys: Arc<dyn ordo_identity::PasskeyStore> = Arc::new(
                    crate::passkeys::PgPasskeyStore::open_on(store_pool.clone())
                        .map_err(|e| BootRefusal::Database(e.to_string()))?,
                );
                let p = Arc::new(ordo_identity::PasskeyProvider::with_stores(
                    rp,
                    keys,
                    ceremonies.clone(),
                ));
                passkey = Some(p.clone());
                Box::new(p)
            }
            crate::email_code::METHOD => {
                let policy = a
                    .email
                    .clone()
                    .expect("auth_from_env reads the email policy for `email`");
                let codes: Arc<dyn crate::email_code::EmailCodeStore> = Arc::new(
                    crate::email_code::PgEmailCodeStore::open_on(store_pool.clone())
                        .map_err(|e| BootRefusal::Database(e.0.to_string()))?,
                );
                let queue: Arc<dyn crate::mail::MailQueue> = Arc::new(
                    crate::mail::PgMailQueue::open_on(store_pool.clone())
                        .map_err(|e| BootRefusal::Database(e.to_string()))?,
                );
                let p = Arc::new(
                    crate::email_code::EmailCodeProvider::new(
                        &cfg.token_secret,
                        policy,
                        codes,
                        queue,
                        directory_store.clone(),
                        if a.auto_onboard {
                            ordo_identity::Provisioning::AutoOnboard
                        } else {
                            ordo_identity::Provisioning::InviteOnly
                        },
                    )
                    .with_recorder(recorder.clone()),
                );
                email = Some(p.clone());
                Box::new(crate::email_code::Registered(p))
            }
            name if oidc_connections.contains_key(name) => {
                let conn = oidc_connections
                    .remove(name)
                    .unwrap_or_else(|| unreachable!("checked just above"));
                let p = Arc::new(
                    ordo_identity::oidc::OidcProvider::new(
                        conn,
                        ceremonies.clone(),
                        crate::oidc::EgressFactory::deployment(
                            a.egress_roots.clone(),
                            a.egress_deny.clone(),
                        ),
                    )
                    .map_err(|e| BootRefusal::Invalid {
                        var: "ORDO_AUTH_METHODS",
                        detail: format!("connection `{name}`: {e}"),
                    })?,
                );
                oidc.push(p.clone());
                Box::new(p)
            }
            name => {
                let conn = connections
                    .remove(name)
                    .unwrap_or_else(|| unreachable!("auth_from_env refused `{name}`"));
                let transport = crate::federation::deployment_transport(
                    &conn,
                    a.egress_roots.clone(),
                    a.egress_deny.clone(),
                );
                let p = Arc::new(
                    ordo_identity::oauth2::OAuth2Provider::new(conn, ceremonies.clone(), transport)
                        .map_err(|e| BootRefusal::Invalid {
                            var: "ORDO_AUTH_METHODS",
                            detail: format!("connection `{name}`: {e}"),
                        })?,
                );
                oauth2.push(p.clone());
                Box::new(p)
            }
        };
        registry
            .register(method, provider)
            .map_err(|e| BootRefusal::Invalid {
                var: "ORDO_AUTH_METHODS",
                detail: e.to_string(),
            })?;
    }
    // A guest's `resume` is always served: it answers only a secret
    // the directory already holds, so with guests never switched on
    // it answers nobody. A new guest is the stored setting's
    // (`auth::guest`).
    registry
        .register(
            crate::auth::guest::METHOD,
            Box::new(crate::auth::guest::GuestProvider::new(
                directory_store.clone(),
            )),
        )
        .map_err(|e| BootRefusal::Invalid {
            var: "ORDO_AUTH_METHODS",
            detail: e.to_string(),
        })?;
    Ok(Providers {
        registry,
        passkey,
        oauth2,
        oidc,
        email,
    })
}

/// Guest sign-in and the human check.
async fn admit_guests(
    state: crate::auth::AuthState,
    a: &AuthConfig,
    pool: &Pool,
    human_check: &mut Option<crate::auth::human::HumanCheck>,
) -> Result<crate::auth::AuthState, BootRefusal> {
    // Guest sign-in: the environment seeds the stored setting, and
    // the boot says so when guests are on with no human check.
    let guest_store = crate::auth::guest::GuestStore::new(pool.clone());
    for note in guest_store
        .boot(&a.guest, now_secs())
        .await
        .map_err(|detail| BootRefusal::Invalid {
            var: crate::auth::guest::SETTING,
            detail: detail.to_string(),
        })?
    {
        eprintln!("  {note}");
    }
    if let Ok(mode) = guest_store.get().await {
        if let Some(line) = crate::auth::guest::unguarded_line(mode, human_check.is_some()) {
            eprintln!("  {line}");
        }
    }
    let state = state.with_guests(crate::auth::guest::Guests::stored(guest_store));
    let state = match human_check.take() {
        Some(check) => state.with_human_check(check),
        None => state,
    };
    Ok(state)
}

/// A person's own verified address.
fn contact_emails(
    a: &AuthConfig,
    cfg: &RuntimeConfig,
    boot: &Boot<'_>,
    state: &crate::auth::AuthState,
    directory_store: &Arc<dyn ordo_identity::DirectoryStore>,
) -> Result<crate::contact_email::ContactEmails, BootRefusal> {
    let Boot {
        pool,
        store_pool,
        recorder,
        ..
    } = *boot;
    // A person's own verified address (owner ruling 2026-10-22).
    // Its codes come from the sign-in provider when `email` is a
    // method, else from one made for confirming addresses only,
    // which the registry never holds.
    let mut contact =
        crate::contact_email::ContactEmails::on_pool(a.email_required.clone(), pool.clone())
            .with_platform_ops(
                crate::platform_ops::specs()
                    .into_iter()
                    .map(|s| s.name)
                    .collect(),
            )
            .with_home(cfg.space.0.clone())
            .with_change_touch(a.email_change_touch)
            .with_stream(recorder.clone());
    if let Some(policy) = a.contact_codes.clone() {
        let queue: Arc<dyn crate::mail::MailQueue> = Arc::new(
            crate::mail::PgMailQueue::open_on(store_pool.clone())
                .map_err(|e| BootRefusal::Database(e.to_string()))?,
        );
        let codes = match state.email.clone() {
            Some(p) => p,
            None => {
                let store: Arc<dyn crate::email_code::EmailCodeStore> = Arc::new(
                    crate::email_code::PgEmailCodeStore::open_on(store_pool.clone())
                        .map_err(|e| BootRefusal::Database(e.0.to_string()))?,
                );
                Arc::new(
                    crate::email_code::EmailCodeProvider::new(
                        &cfg.token_secret,
                        policy,
                        store,
                        queue.clone(),
                        directory_store.clone(),
                        ordo_identity::Provisioning::InviteOnly,
                    )
                    .with_recorder(recorder.clone()),
                )
            }
        };
        contact = contact.with_mail(codes, queue);
    }
    if !a.email_required.is_off() {
        eprintln!(
            "  {}={}: a signed-in person needs a verified email address for those ops",
            crate::contact_email::REQUIRED_ENV,
            a.email_required.word()
        );
    }
    Ok(contact)
}

/// G14: console keys.
async fn wire_console_keys(
    state: &Arc<crate::auth::AuthState>,
    a: &AuthConfig,
    cfg: &RuntimeConfig,
    pool: &Pool,
) -> Result<(), BootRefusal> {
    // G14: console keys, in the control database. A challenge is
    // stateless, under a MAC key every replica derives from the
    // token secret.
    let console_store = crate::console_keys::ConsoleKeyStore::pg(pool.clone());
    console_store
        .ensure_tables()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let mut keys = crate::console_keys::ConsoleKeys::new(
        console_store,
        crate::console_keys::ConsoleKeys::challenge_key_from(&cfg.token_secret),
        a.console_session_secs,
        &cfg.space.0,
    );
    // With the identity service the console calls the door as the
    // signed-in person; a console key left here must not sign in
    // (`plan-identity-service.md` 6, G14).
    if crate::identity_keys::IdentitySettings::from_env()
        .ok()
        .flatten()
        .is_some()
    {
        keys = keys.closed_by(crate::identity_keys::URL_ENV);
    }
    state.wire_console_keys(Arc::new(keys));
    Ok(())
}

/// Step 11: the security drain, before the door.
async fn start_security_drain(
    cfg: &mut RuntimeConfig,
    boot: &Boot<'_>,
) -> Result<SecurityDrain, BootRefusal> {
    let Boot {
        pool,
        metrics,
        keys,
        recorder,
        spaces,
        ..
    } = *boot;
    // 11 — the security drain, BEFORE the door.
    //
    // Retention is handed to the supervisor's `secevent.retain` worker
    // rather than run from the drain's own loop, so it is leader-only,
    // counted and quarantinable like every other cadence.
    // T2: the one resolver again. A security event carries a space, and
    // the space-scoped half of `$secevents` lives in that space's own
    // database; a drain resolving through its own pool would write a
    // tenant's events into the control database, where the tenant's own
    // retention pass would never see them.
    //
    // The checkpoint key first (`plan-identity-service.md` section 7): the
    // set one, or the one made at first boot and sealed in `$securitykey`.
    // No key turns the feature off and says why; it never refuses the boot.
    let checkpoint_signer = match crate::security_key::resolve(
        ordo_secevent::security_signer_from_env(),
        &crate::security_key::SecurityKeyStore::pg(pool.clone()),
        keys.as_ref(),
        now_secs(),
    )
    .await
    {
        Ok(key) => {
            eprintln!(
                "  security checkpoint key ({}); verify with {}",
                key.source.word(),
                key.published()
            );
            cfg.security_checkpoint = true;
            crate::secdrain::CheckpointSigner::Resolved(key.signer, key.source.word())
        }
        Err(e) => {
            eprintln!("  security checkpoints are off: {e}");
            cfg.security_checkpoint = false;
            crate::secdrain::CheckpointSigner::Unavailable(e.to_string())
        }
    };
    let secdrain = SecurityDrain::start_routed(
        recorder.clone(),
        pool.clone(),
        spaces.pools().clone(),
        metrics.clone(),
        crate::secdrain::DrainConfig {
            supervised_retention: true,
            checkpoint_signer,
            ..crate::secdrain::DrainConfig::default()
        },
    )
    .await
    .map_err(|e| BootRefusal::Database(e.to_string()))?;
    Ok(secdrain)
}

/// The access engine and the program it was built over.
struct AccessEngine {
    live: Arc<crate::deploy::Loaded>,
    access: Arc<SwappableAccess>,
}

/// Steps 9 and 10: the access engine.
async fn build_access(
    cfg: &RuntimeConfig,
    boot: &Boot<'_>,
    delegations: &Arc<crate::delegation::PgDelegationRegistry>,
    revocations: &Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    auth: &Option<Signin>,
) -> Result<AccessEngine, BootRefusal> {
    let Boot {
        pool,
        metrics,
        recorder,
        credentials,
        deployment,
        second_levels,
        ..
    } = *boot;
    // 9/10 — the access engine from the POOL, never the `psql` fork.
    let live = deployment.current();
    let named = crate::first_program::NamedOwners::of(&cfg.space.0, &cfg.deployment_owners);
    let BootDoor {
        door,
        unread,
        before_members,
    } = door_for(
        &live.fixture,
        pool,
        &cfg.token_secret,
        metrics,
        recorder.clone(),
        delegations.clone(),
        revocations.clone(),
        credentials,
        named.clone(),
    )
    .await?;
    let access = Arc::new(SwappableAccess::new(door));
    access
        .wire_named_owners(named, boot.keys.clone(), before_members)
        .await;
    access.wire_second_step(second_levels.clone());
    {
        // Shares and grants pin, and are judged by, the tenant's own
        // version (`plan-versions.md` §1.7).
        let versions = deployment.clone();
        access.wire_tenant_versions(Arc::new(move |space| {
            ordo_api::OpRegistry::version_in(versions.as_ref(), &space.0)
        }));
        let kills = deployment.clone();
        access.wire_killed_grants(Arc::new(move |space, grant| {
            kills.grant_killed(&space.0, &grant.0)
        }));
    }
    access.wire_console_home(&cfg.space.0);
    // A space whose keys are gone was deleted: the door refuses it as a
    // space that never existed, before its next rebuild (PR 59 finding).
    access.wire_custody(crate::custody_probe(deployment.clone()));
    // Staging clones (`plan-versions.md` §3.4): who opens one. A deployment
    // that never cloned reads an empty register.
    let clone_access = crate::clones::CloneAccess::new();
    if let Err(e) = clone_access.refresh(pool).await {
        eprintln!("  the staging clones could not be read: {e}");
    }
    access.wire_clones(clone_access);
    if let Some(c) = auth.as_ref().and_then(|(a, _)| a.contact().cloned()) {
        access.wire_contact(c);
    }
    access.note_unread(unread, Vec::new());
    access.note_built_over(std::slice::from_ref(&live));
    access.wire_deployment(deployment.clone());
    let grace = crate::directory::stale_grace_from(
        std::env::var(crate::directory::STALE_GRACE_SETTING)
            .ok()
            .as_deref(),
    )
    .map_err(|detail| BootRefusal::Invalid {
        var: crate::directory::STALE_GRACE_SETTING,
        detail,
    })?;
    access.set_stale_grace(grace).await;
    Ok(AccessEngine { live, access })
}

/// The identity service's keys and the door for other deployments.
async fn wire_identity_service(
    boot: &Boot<'_>,
    access: &Arc<SwappableAccess>,
    auth: &Option<Signin>,
) -> Result<Arc<crate::peer_door::PeerDoor>, BootRefusal> {
    let pool = boot.pool;
    // Step 3 of `plan-identity-service.md`: the identity service's keys,
    // from `$identitykeys` first so a restart with the service down still
    // verifies, then fetched. Unset, the door accepts no deployment token.
    // The door for other deployments, kept for the ops that answer them.
    let peer_door: Arc<crate::peer_door::PeerDoor>;
    let var: crate::peer_settings::Settings = Arc::new(|k: &str| std::env::var(k).ok());
    match crate::identity_keys::IdentitySettings::from_env()
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?
    {
        None => {
            eprintln!(
                "  {} is unset: the door accepts no deployment token",
                crate::identity_keys::URL_ENV
            );
            // API keys need no identity service, and the same door proves
            // them.
            let peer = Arc::new(crate::peer_door::PeerDoor::new(
                None::<Arc<crate::identity_keys::IdentityKeys>>,
                None,
                Some(pool.clone()),
                var.clone(),
                Arc::new(now_secs),
            ));
            peer.reload_held().await;
            peer_door = peer.clone();
            access.wire_peer(peer);
        }
        Some(settings) => {
            let store = crate::identity_keys::IdentityKeyStore::pg(pool.clone());
            store
                .ensure_table()
                .await
                .map_err(|e| BootRefusal::Database(e.to_string()))?;
            let shown = settings.url.display();
            let keys = Arc::new(crate::identity_keys::IdentityKeys::new(
                settings,
                store,
                Arc::new(now_secs),
            ));
            match keys.boot().await {
                Ok(()) => eprintln!("  identity service at {shown}: {} key(s)", keys.held_keys()),
                Err(e) => eprintln!(
                    "  identity service at {shown}: {e}; verifying with {} stored key(s) \
                     and fetching again on schedule",
                    keys.held_keys()
                ),
            }
            keys.spawn_refresher();
            // The door for other deployments (step G3): their tokens are
            // signed with the same keys, and name a person this deployment
            // knows through its connection to the service.
            let peer = crate::peer_door::PeerDoor::new(
                keys.clone(),
                auth.as_ref().map(|(a, _)| a.clone()),
                Some(pool.clone()),
                var.clone(),
                Arc::new(now_secs),
            );
            if let Err(why) = peer.settings() {
                eprintln!("  {why}");
            }
            let peer = Arc::new(peer);
            // The calling spaces each tenant let in (I3), the API keys and
            // the serving grants, before the door serves; read again with
            // every access rebuild.
            peer.reload_held().await;
            peer_door = peer.clone();
            access.wire_peer(peer);
            access.wire_identity_keys(keys);
            if let Some(note) =
                crate::provision::ignored_deployment_owners_note(&|k: &str| std::env::var(k).ok())
            {
                eprintln!("  {note}");
            }
        }
    }
    // A deployment tied to a grant before API keys took the names that begin
    // `key-` would find its every call refused.
    if let Some(detail) = peer_door.grant_tied_to_a_key_name() {
        return Err(BootRefusal::Invalid {
            var: "ORDO_GRANTEE_<NAME>_CLIENT",
            detail,
        });
    }
    Ok(peer_door)
}

/// Cross-node invalidation.
async fn connect_bus(
    boot: &Boot<'_>,
    live: &Arc<crate::deploy::Loaded>,
) -> Result<Arc<crate::invalidation::PgInvalidationBus>, BootRefusal> {
    let Boot {
        metrics, spaces, ..
    } = *boot;
    // Cross-node invalidation, so `?live=1` means something with more than
    // one replica.
    //
    // **A listener per database, through the same resolver everything else
    // resolves through.** `?live=1` is delivered by Postgres `NOTIFY`, and
    // a notification reaches only sessions connected to the database it was
    // sent from (`invalidation.rs`'s own note). A bus listening on the
    // control database alone would deliver nothing at all for a tenant, and
    // would do it silently: the subscription succeeds, the write succeeds,
    // and the update never arrives.
    let pg_bus = Arc::new(
        crate::invalidation::PgInvalidationBus::connect_routed(
            &live.fixture,
            spaces.pools().clone(),
            Some(metrics.clone()),
        )
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    Ok(pg_bus)
}

/// What decides the bucket routing, read while `cfg` is whole.
struct BlobSwitches {
    bucket_credentials: Option<Arc<dyn ordo_exec::creds::BucketCredentials>>,
    register_buckets: bool,
    allow_plaintext_endpoint: bool,
}

/// The bucket routing's switches.
fn read_blob_switches(cfg: &RuntimeConfig) -> Result<BlobSwitches, BootRefusal> {
    // U5: taken before the destructure below, because both are read where
    // the blob tier is built and `cfg` is gone by then. The credential
    // provider is resolved here rather than inside the match arm for the
    // same reason the boot's own refusals are read where `cfg` is still
    // whole: the refusal belongs to configuration, not to assembly.
    let blob_routing = cfg.blob_routing;
    let bucket_credentials = match blob_routing {
        BlobRouting::Single => None,
        BlobRouting::Attached => Some(bucket_credentials_for_routing(cfg)?),
    };
    // 18p U6, read here for `bucket_credentials`' reason: `cfg` is whole,
    // and the one condition that decides both the registration and the
    // wiring must be evaluated from the same value the registration above
    // used.
    let register_buckets = buckets_wired(cfg);
    // The loopback exception's dev flag (D-S6). Read at the edge and passed
    // down, exactly as `HostAllowlist` is and for the same reason: a check
    // that reaches for a process global cannot be tested beside another
    // test that wants the other answer.
    let allow_plaintext_endpoint = ordo_env::switch_on("ORDO_DEV_UNSAFE_BUCKET_ENDPOINT", false);
    Ok(BlobSwitches {
        bucket_credentials,
        register_buckets,
        allow_plaintext_endpoint,
    })
}

/// The one signer, and the door's layer-1 attestation over it.
struct Attestation {
    signer_for_workers: Option<Arc<ordo_commandlog::Ed25519Signer>>,
    attest: Arc<dyn ordo_api::attest::AttestationSource>,
}

/// The attestation source.
fn attestation(
    pool: &Pool,
    checkpoint: Option<ordo_commandlog::sign::Ed25519Signer>,
) -> Attestation {
    // One signer, shared: the door's layer-1 attestation and the checkpoint
    // and attestation workers must sign under the same key, or a receiver
    // holding the published verifying key can check one and not the other.
    let signer_for_workers: Option<Arc<ordo_commandlog::Ed25519Signer>> = checkpoint.map(Arc::new);
    let attest: Arc<dyn ordo_api::attest::AttestationSource> = match &signer_for_workers {
        Some(signer) => Arc::new(crate::attest::PgAttestation::new(
            pool.clone(),
            Box::new(SharedSigner(signer.clone())),
        )),
        None => Arc::new(ordo_api::attest::NoAttestation),
    };
    Attestation {
        signer_for_workers,
        attest,
    }
}

/// The blob tier, when a store is configured.
struct BlobTier {
    blob_label: Option<String>,
    blobs: Option<ordo_api::blob::BlobState>,
    stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
    pipeline: Option<Arc<ordo_blob::BlobPipeline>>,
    buckets: Option<Arc<crate::bucket_ops::BucketOps>>,
    blob_door: Option<Arc<dyn ordo_exec::import::BlobDoor>>,
}

/// Mounts the blob tier.
async fn mount_blobs(
    blob: Option<BlobBinding>,
    switches: BlobSwitches,
    boot: &Boot<'_>,
    access: &Arc<SwappableAccess>,
) -> Result<BlobTier, BootRefusal> {
    let BlobSwitches {
        bucket_credentials,
        register_buckets,
        allow_plaintext_endpoint,
    } = switches;
    let Boot {
        pool, keys, spaces, ..
    } = *boot;
    // The blob tier, mounted when a store is configured.
    //
    // Held on the `Runtime` because the sweep (R3) and the exit ops both
    // need the same one — two resolvers over one bucket would be two
    // answers to "where are this space's bytes". The pipeline is shared
    // with the exit ops for the same reason.
    //
    // **One resolver, and the pipeline takes that one.** The door's write
    // and read path used to be handed the bare store while the sweep, the
    // re-seal pass and `erase_space` were handed the resolver, so the one
    // path that creates objects was the one path with no per-space seam.
    // It now takes `stores` itself, which is the same `Arc` the other
    // three ask, so there is exactly one answer to where a space's bytes
    // live and turning on an attached resolver reaches the door, the
    // export, the sweep and the erase together.
    //
    // **U5: which resolver, decided by `ORDO_BLOB_ROUTING` and by nothing
    // else.** `Single` is `SingleStore` over the one binding
    // `ORDO_BLOB_STORE` named, which is every deployment before U5 and
    // stays the default. `Attached` reads `$spacebucket`, so a space with
    // a row there resolves to its own bucket and every other space still
    // resolves to that same binding, which is what makes turning the
    // switch on a no-op until something is actually attached.
    //
    // The control pool and the default store are passed separately
    // because they are not the same question, exactly as T4 passes the
    // control pool and the default pool: one is where the attachment is
    // read, the other is where a space with no attachment is served.
    let (blob_label, blobs, stores, pipeline, buckets, blob_door) = match blob {
        None => (None, None, None, None, None, None),
        Some(BlobBinding { store, label, own }) => {
            let stores: Arc<dyn ordo_blob::StoreResolver> = match bucket_credentials.clone() {
                None => Arc::new(ordo_blob::SingleStore::new(store)),
                // The table is ensured here and only here, on the one path
                // that reads it. A deployment on `single` issues no
                // statement it did not issue before the switch existed,
                // which is half of what "behaves identically" has to mean;
                // `bucket_ops::attach` ensures it on its own path for the
                // same reason.
                Some(credentials) => {
                    ordo_exec::bucket::ensure_table(pool)
                        .await
                        .map_err(|e| BootRefusal::Database(e.to_string()))?;
                    Arc::new(ordo_exec::bucket::AttachedStores::new(
                        pool.clone(),
                        store,
                        credentials,
                    ))
                }
            };
            let pipeline = Arc::new(ordo_blob::BlobPipeline::new(
                stores.clone(),
                keys.clone(),
                ordo_blob::BlobPolicy::DEFAULT,
            ));
            // **One door, two handles.** The HTTP blob route takes it as a
            // `BlobPort` and `std.space.import` takes it as a `BlobDoor`,
            // and they are the same `Arc` rather than two structures built
            // the same way: `PlatformBlobs`' own field doc says why a second
            // resolver would be a second answer to where a space's rows and
            // bytes are, and `plan-blob-chain.md` C1-C8 ruled there is one
            // upload path. Two doors would satisfy `upload_seam.rs`, which
            // counts call sites in the source, and still be the defect it
            // exists to catch.
            let door = Arc::new(crate::blob::PlatformBlobs {
                spaces: spaces.clone(),
                pipeline: (*pipeline).clone(),
            });
            let port: Arc<dyn ordo_api::BlobPort> = door.clone();
            // **18p U6: `std.space.attachBucket`'s state.** Built only when
            // `register_buckets` says the op is registered, which is the
            // `PlatformOps` invariant read from one place. The pieces are
            // each argued where they are declared on `BucketOps`; what is
            // decided *here* is that the resolver's credential provider and
            // the op's are the **same** `Arc`, so the material the probe
            // signs with is the material the next upload signs with.
            let buckets = match (register_buckets, bucket_credentials) {
                (true, Some(credentials)) => {
                    Some(Arc::new(crate::bucket_ops::BucketOps {
                        pool: pool.clone(),
                        pools: spaces.pools().clone(),
                        stream: Some(access.recorder.clone()),
                        credentials,
                        // One list, shared with the database tier (D-S6).
                        // The same constructor `tenant_ops::Routing` reads.
                        hosts: crate::provision::HostAllowlist::from_env(),
                        own_store: own,
                        allow_plaintext: allow_plaintext_endpoint,
                        probe: Arc::new(crate::bucket_ops::HeadProbe),
                        now: Arc::new(now_secs),
                    }))
                }
                // `register_buckets` already requires a credential
                // provider, so the second arm is unreachable from
                // `from_env`. It is a `None` rather than a refusal because
                // an embedder who hand-built a config with one and not the
                // other gets an unregistered op, which is the state
                // `PlatformOps` is built to express, rather than a boot
                // that dies over an optional feature.
                _ => None,
            };
            (
                Some(label),
                Some(ordo_api::blob::BlobState {
                    port,
                    limits: ordo_api::blob::BlobLimits::DEFAULT,
                }),
                Some(stores),
                Some(pipeline),
                buckets,
                Some(door as Arc<dyn ordo_exec::import::BlobDoor>),
            )
        }
    };
    Ok(BlobTier {
        blob_label,
        blobs,
        stores,
        pipeline,
        buckets,
        blob_door,
    })
}

/// G3: the executor an accepted share writes its acl rows through.
fn share_acl(boot: &Boot<'_>, pg: &PoolConfig) -> Arc<dyn crate::share_accept::AclRunner> {
    let Boot {
        deployment, spaces, ..
    } = *boot;
    // G3: an accepted share writes its acl rows through the same executor
    // the door dispatches program ops to, as the sharer, so the rows land in
    // the sharer's own chain under the sharer's guards.
    Arc::new(crate::share_accept::ExecutorAcl {
        executor: Arc::new(crate::FixtureExecutor {
            spaces: spaces.clone(),
            pg: ordo_conformance::Pg {
                db: pg.db.clone(),
                ..ordo_conformance::Pg::default()
            },
            page_size: crate::executor::PAGE_ROWS,
        }),
        registry: deployment.clone(),
    })
}

/// A tenant's own CORS origins, loaded.
async fn load_tenant_origins(
    boot: &Boot<'_>,
) -> Result<Arc<crate::tenant_origins::TenantOriginMap>, BootRefusal> {
    let Boot { pool, recorder, .. } = *boot;
    // A tenant's own CORS origins (`design-public-path.md` §8). Off until
    // the deployment owner sets `ORDO_CORS_TENANT_ORIGINS_MAX`.
    let tenant_origins = {
        let env = |k: &str| std::env::var(k).ok();
        let max = crate::tenant_origins::max_from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
        let map = Arc::new(
            crate::tenant_origins::TenantOriginMap::new(max, pool.clone())
                .with_stream(recorder.clone()),
        );
        map.ensure_table()
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        map.load()
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        map
    };
    Ok(tenant_origins)
}

/// Proxy mode's pacer.
fn proxy_pacer(metrics: &Arc<Metrics>) -> Result<Option<Arc<crate::proxy::Pacer>>, BootRefusal> {
    // Proxy mode (`crate::proxy`): off until the deployment owner names the
    // header and the proxies trusted to set it. Slows a busy visitor down,
    // never refuses one.
    let pacer = {
        let env = |k: &str| std::env::var(k).ok();
        crate::proxy::from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?
            .map(|(settings, trusted)| {
                println!(
                    "proxy mode: on, reading {} from {} (slows after {} tokenless requests a \
                     minute; never refuses)",
                    settings.header,
                    settings.trusted.join(", "),
                    settings.slow_after
                );
                Arc::new(crate::proxy::Pacer::new(
                    settings,
                    trusted,
                    Some(metrics.clone()),
                ))
            })
    };
    Ok(pacer)
}

/// The app secrets for backend functions.
async fn open_secrets(
    boot: &Boot<'_>,
    space: &SpaceId,
) -> Result<Arc<crate::secrets::SecretStore>, BootRefusal> {
    let Boot {
        pool,
        keys,
        deployment,
        ..
    } = *boot;
    // Backend functions: the app secrets, sealed under the deployment's own
    // keys in the control database, bound by the serving program.
    let secrets = Arc::new(
        crate::secrets::SecretStore::pg(pool.clone(), keys.clone(), &space.0)
            .following(deployment.clone()),
    );
    secrets
        .ensure_table()
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    Ok(secrets)
}

/// The membership commands' wiring, part of the platform ops' state.
async fn member_wiring<'a>(
    boot: &Boot<'a>,
    auth: &Option<AuthConfig>,
    token_secret: [u8; 32],
    access: &Arc<SwappableAccess>,
    revocations: &Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
) -> Result<MemberWiring<'a>, BootRefusal> {
    let Boot {
        pool,
        store_pool,
        metrics,
        deployment,
        ..
    } = *boot;
    Ok(MemberWiring {
        token_secret,
        metrics,
        deployment,
        directory: match auth {
            Some(_) => Some(Arc::new(
                crate::principal_directory::PgDirectoryStore::open_on(store_pool.clone())
                    .map_err(|e| BootRefusal::Database(e.to_string()))?,
            )),
            None => None,
        },
        tickets: match auth {
            Some(_) => {
                crate::tickets::ensure_table(pool)
                    .await
                    .map_err(|e| BootRefusal::Database(e.to_string()))?;
                let store = crate::tickets::PgTicketStore::open_on(store_pool.clone())
                    .map_err(|e| BootRefusal::Database(e.to_string()))?;
                Some(Arc::new(
                    crate::tickets::Tickets::new(Arc::new(store))
                        .with_recorder(access.recorder.clone()),
                ))
            }
            None => None,
        },
        // The same switch as the identity-enrolment policy above, read
        // as what it now is: the ceiling. A deployment with no
        // authentication has no sign-in to admit anybody through, and
        // gets the narrower one.
        ceiling: crate::admission::Ceiling::from_auto_onboard(
            auth.as_ref().is_some_and(|a| a.auto_onboard),
        ),
        credentials: match (auth, revocations) {
            (Some(a), Some(revocations)) => Some(CredentialWiring {
                store: Arc::new(
                    crate::credentials::PgCredentialStore::open_on(store_pool.clone())
                        .map_err(|e| BootRefusal::Database(e.to_string()))?,
                ),
                revocations: revocations.clone(),
                session_max_secs: a.session_max_secs,
                // Off unless the deployment says so: an administrator
                // typing somebody's password is the less secure shape
                // and the owner ruled it a recorded option (A4).
                allow_temporary: temporary_passwords_from(
                    std::env::var("ORDO_AUTH_TEMPORARY_PASSWORDS")
                        .ok()
                        .as_deref(),
                )?,
            }),
            _ => None,
        },
    })
}

/// What the sign-in routes take from the platform ops.
struct ForSignin {
    enrolment_ops: EnrolmentOps,
    members_for_hold: Option<Arc<crate::member_ops::MemberOps>>,
    tenants_for_signup: Option<Arc<crate::tenant_ops::TenantOps>>,
    share_for_auth: Option<Arc<crate::share_ops::ShareOps>>,
    release_for_auth: Option<Arc<crate::release_ops::ReleaseOps>>,
    links_for_auth: Option<Arc<crate::share_links::ShareLinks>>,
    consent_for_auth: Option<Arc<crate::consent::Ceremony>>,
}

/// The admission and the credential ops enrolment adds to the sign-in.
type EnrolmentOps = (
    Option<Arc<crate::admission::Admission>>,
    Option<Arc<crate::credential_ops::CredentialOps>>,
);

/// The platform ops' handles taken before `platform_ops` moves into the
/// door.
struct Split {
    for_signin: ForSignin,
    apply_for_backfills: Option<Arc<crate::apply_op::DeploymentOps>>,
}

/// Takes the handles the sign-in routes and the backfills need.
fn split_platform_ops(
    platform_ops: &crate::platform_ops::PlatformOps,
    keys: &Arc<dyn KeyProvider>,
) -> Split {
    // Kept for the sign-in routes; `platform_ops` moves into the door below.
    let enrolment_ops = (
        platform_ops.admission.clone(),
        platform_ops.credentials.clone(),
    );
    // The membership commands' store, for the hold a tenant may put on a
    // recovered person (R6).
    let members_for_hold = platform_ops.members.clone();
    // The sign-in hook of self-serve provisioning gives a person a tenant
    // through the same `TenantOps` the platform op uses (P2).
    let tenants_for_signup = platform_ops.tenants.clone();
    // The share routes call the same `ShareOps` the platform ops do (G3).
    let share_for_auth = platform_ops.share.clone();
    let release_for_auth = platform_ops.release.clone();
    let links_for_auth = platform_ops.links.clone();
    // The agent's half of the consent ceremony (11-4b) runs the same state.
    let consent_for_auth = platform_ops.consent.clone();
    // A stored step's backfill functions run on this node's backend
    // functions (10b, B6), handed over once they are built below.
    let apply_for_backfills = platform_ops.apply.clone();
    // A stored step that seals a field (increment 13) takes its leases
    // from the deployment's custody.
    if let Some(apply) = &apply_for_backfills {
        let _ = apply.backfill_keys.set(keys.clone());
    }
    Split {
        for_signin: ForSignin {
            enrolment_ops,
            members_for_hold,
            tenants_for_signup,
            share_for_auth,
            release_for_auth,
            links_for_auth,
            consent_for_auth,
        },
        apply_for_backfills,
    }
}

/// Step G4: the door and the client for other deployments. Answers the
/// live reads of each granter's grant (step G10), not yet started, when
/// there is a client.
async fn wire_peer_ops(
    platform_ops: &crate::platform_ops::PlatformOps,
    peer_door: &Arc<crate::peer_door::PeerDoor>,
    boot: &Boot<'_>,
    space: &SpaceId,
) -> Option<Arc<crate::peer_watch::PeerWatch>> {
    let Boot {
        keys, deployment, ..
    } = *boot;
    // Step G4 of `plan-federation-grants.md`: the granter's ops get the door
    // for other deployments; the key registration gets the client, signing
    // with a key derived from this deployment's custody. The deploy ops
    // are handed it from the platform ops (`PlatformOps::peers`).
    if let Some(peer_ops) = &platform_ops.peer {
        let _ = peer_ops.door.set(peer_door.clone());
        // The one construction, which `ordo apply --direct` calls too
        // (owner, 2026-11-30, ask 28).
        match crate::peer_client::for_deployment(
            keys.clone(),
            &space.0,
            peer_ops.pool.clone(),
            Arc::new(|k: &str| std::env::var(k).ok()),
            Arc::new(now_secs),
        )
        .await
        {
            Ok(crate::peer_client::ForDeployment { client, warning }) => {
                if let Some(e) = warning {
                    eprintln!("  the grantee key's version could not be read ({e})");
                }
                let _ = peer_ops.client.set(client.clone());
                // Step G5: a peer with `ORDO_PEER_<NAME>_URL` is read
                // through its door with the same client.
                // A tenant in a database of its own reads through the
                // door too; its people's sign-in links are in the
                // deployment's own database (step G7).
                let reads = Arc::new(
                    crate::peer_reads::DoorReads::new(
                        client.clone(),
                        Arc::new(|k: &str| std::env::var(k).ok()),
                    )
                    .with_directory(peer_ops.pool.clone()),
                );
                // The same reads make a person's `std.peer.setGrantee` call.
                let _ = peer_ops.reads.set(reads.clone());
                deployment.set_peer_reads(reads);
                // Step G10: the same client follows each granter's grant.
                return Some(crate::peer_watch::PeerWatch::new(
                    client,
                    peer_ops.pool.clone(),
                    Arc::new(now_secs),
                ));
            }
            Err(e) => eprintln!(
                "  the grantee key could not be derived ({e}); this deployment cannot call \
                 another deployment's door"
            ),
        }
    }
    None
}

/// Tenant-owned sign-in providers.
fn wire_tenant_providers(
    auth: &Option<Signin>,
    auth_config: Option<&AuthConfig>,
    platform_ops: &crate::platform_ops::PlatformOps,
    enrolment_ops: &EnrolmentOps,
    keys: &Arc<dyn KeyProvider>,
    space: &SpaceId,
) {
    // Tenant-owned sign-in providers (`plan-tenant-providers.md`): one state
    // for the four ops and the sign-in routes. Wired whenever there is
    // authentication, so the ops answer, off, with the setting to change.
    if let (Some((state, _)), Some(a), Some(members)) =
        (auth, auth_config, platform_ops.members.clone())
    {
        if let (Some(directory), Some(ceremonies)) =
            (members.directory.clone(), state.ceremonies.clone())
        {
            let public_url = a.tenant_providers.clone();
            let unused = || {
                crate::federation::parse_return_urls("https://unused.invalid", false)
                    .expect("a fixed address parses")
            };
            let mut tc = crate::tenant_providers::TenantConnections::new(
                public_url.is_some(),
                members,
                directory,
                keys.clone(),
                ceremonies,
                crate::oidc::EgressFactory::deployment(
                    a.egress_roots.clone(),
                    a.egress_deny.for_tenant_providers(),
                ),
                public_url.as_deref().unwrap_or("https://unused.invalid"),
                a.returns.clone().unwrap_or_else(unused),
                &space.0,
            );
            if let Some(admission) = enrolment_ops.0.clone() {
                tc = tc.with_admission(admission);
            }
            tc = tc
                .with_oidc_defaults(a.oidc_defaults.clone())
                .with_lock_wait_ms(a.tenant_lock_wait_ms);
            let tc = Arc::new(tc);
            let _ = platform_ops.tenant_connections.set(tc.clone());
            state.wire_tenant_connections(tc);
        }
    }
}

/// The quota ledger and the gate the door checks.
struct Quotas {
    quotas: Option<Arc<crate::quotas::PgQuotas>>,
    quota_gate: Arc<dyn ordo_api::QuotaGate>,
}

/// 17n M2: the quota gate.
fn choose_quota_gate(metrics: &Arc<Metrics>, exempt: &crate::quotas::QuotaExemption) -> Quotas {
    // 17n M2: `PgQuotas` when the ledger is on, `NoQuota` otherwise — a
    // deployment with no `$quotas` row is never refused either way, since
    // `PgQuotas::check` starts with nothing configured and only gates what
    // `ordo quota set` has actually populated.
    let quotas: Option<Arc<crate::quotas::PgQuotas>> = metrics
        .usage_enabled()
        .then(|| Arc::new(crate::quotas::PgQuotas::new(metrics.clone())));
    let quota_gate: Arc<dyn ordo_api::QuotaGate> = match &quotas {
        Some(q) => Arc::new(crate::quotas::ExemptingGate {
            inner: q.clone(),
            exempt: exempt.clone(),
        }),
        None => Arc::new(ordo_api::NoQuota),
    };
    Quotas { quotas, quota_gate }
}

/// The public read path's cache and CDN hook.
fn read_public_path(metrics: &Arc<Metrics>) -> Result<ordo_api::PublicPath, BootRefusal> {
    // The public read path's cache and CDN hook (`design-public-path.md` §3,
    // §9). Read at every boot; a bad value refuses the boot by name.
    let public_path = {
        let env = |k: &str| std::env::var(k).ok();
        let settings = crate::public::settings_from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
        let deny = ordo_egress::DenyList::from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
        let read_file = |path: &str| std::fs::read_to_string(path).map_err(|e| e.to_string());
        let purge = crate::public::purge_from_vars(&env, &read_file, deny.clone())
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
        let human = crate::public::human_from_vars(&env, &read_file, deny)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
        ordo_api::PublicPath::with_hooks(
            settings,
            ordo_api::PublicHooks {
                purge,
                human,
                monitor: Some(Arc::new(crate::public::MetricsMonitor(metrics.clone()))),
            },
        )
    };
    Ok(public_path)
}

/// External entities: the gate, and the timer that re-reads them.
fn watch_external(
    boot: &Boot<'_>,
) -> Result<Arc<crate::external_check::ExternalGate>, BootRefusal> {
    let Boot {
        pool,
        deployment,
        spaces,
        ..
    } = *boot;
    // External entities (slice C, `external-entities`): a timer re-reads the
    // tables the served program declares, and while one is down every op
    // that reads it answers `external_changed`. The boot read refuses a bad
    // interval by name.
    let external_every = crate::external_check::watch_interval_from_env().map_err(|detail| {
        BootRefusal::Invalid {
            var: crate::external_check::WATCH_ENV,
            detail,
        }
    })?;
    // Every version this node serves is read, and a hold holds only the
    // tenants of the version it was found for (`plan-evolution-federation.md`
    // step F3).
    let external_gate = {
        let active = deployment.clone();
        let served = deployment.clone();
        let for_space = deployment.clone();
        crate::external_check::ExternalGate::per_version(
            Arc::new(move || active.current().fixture.clone()),
            Arc::new(move || {
                let mut out = vec![served.current()];
                out.extend(served.others());
                out.into_iter()
                    .map(|l| (l.version.clone(), l.fixture.clone()))
                    .collect()
            }),
            Arc::new(move |space: &str| match for_space.for_space(space) {
                Ok((l, _)) => l.fixture.clone(),
                Err(_) => for_space.current().fixture.clone(),
            }),
        )
    };
    // The tenants with a database of their own are read on the same tick,
    // each in its own database (step F3).
    let tenants: crate::external_check::Tenants = {
        let (control, spaces) = (pool.clone(), spaces.clone());
        Arc::new(move || {
            let (control, spaces) = (control.clone(), spaces.clone());
            Box::pin(async move {
                let all = match ordo_exec::spacedb::all(&control).await {
                    Ok(a) => a,
                    Err(e) if e.is_missing_table() => return Ok(Vec::new()),
                    Err(e) => return Err(e.to_string()),
                };
                let mut out = Vec::new();
                for (space, _) in all {
                    // A tenant whose database cannot be routed now is the
                    // resolver's to report; it is read on a later tick.
                    if let Ok(p) = spaces.pool_of(&space.0).await {
                        out.push((space.0, p));
                    }
                }
                Ok(out)
            })
        })
    };
    crate::external_check::spawn_watch(
        external_gate.clone(),
        pool.clone(),
        external_every,
        Some(tenants),
    );
    Ok(external_gate)
}

/// The executor the door dispatches to.
fn dispatch_executor(
    boot: &Boot<'_>,
    pg: &PoolConfig,
    platform_ops: Arc<crate::platform_ops::PlatformOps>,
    external_gate: Arc<crate::external_check::ExternalGate>,
    exempt: &crate::quotas::QuotaExemption,
) -> Arc<crate::metrics::MeteredExecutor> {
    let Boot {
        metrics, spaces, ..
    } = *boot;
    // Metered outside, platform ops inside, so a platform op's duration
    // is timed like any other op's. With the order reversed the
    // platform executor answers `std.space.*` before the meter is
    // reached, and those ops would never appear in the histograms.
    Arc::new(
        crate::metrics::MeteredExecutor::new(
            Arc::new(crate::external_check::ExternalGated::new(
                Arc::new(crate::platform_ops::PlatformExecutor::new(
                    Arc::new(crate::FixtureExecutor {
                        spaces: spaces.clone(),
                        // The `Pg` handle `FixtureExecutor` still carries. It is
                        // used by nothing on the dispatch path — see the note on
                        // the field — and the door's access question goes
                        // through `SwappableAccess`, never through
                        // `MemberAccess`.
                        pg: ordo_conformance::Pg {
                            db: pg.db.clone(),
                            ..ordo_conformance::Pg::default()
                        },
                        page_size: crate::executor::PAGE_ROWS,
                    }),
                    platform_ops,
                )),
                external_gate,
            )),
            metrics.clone(),
        )
        .exempting(exempt.as_usage()),
    )
}

/// The platform routes' state.
fn platform_state(
    wired: &Wired<'_>,
    secdrain: &SecurityDrain,
    external_for_health: Arc<crate::external_check::ExternalGate>,
    blob_label: Option<String>,
    credential_labels: Vec<String>,
    warnings: Vec<crate::tightened::Tightened>,
) -> PlatformState {
    let Wired {
        boot,
        access,
        space,
        ..
    } = *wired;
    let Boot {
        pool,
        metrics,
        keys,
        deployment,
        spaces,
        ..
    } = boot;
    PlatformState::new(
        access.clone(),
        deployment.clone(),
        pool.clone(),
        keys.clone(),
        space.0.clone(),
        metrics.clone(),
    )
    .with_security_drain(secdrain.health())
    // 17aa: the resolver readiness reads its quarantine register from, so
    // a space the boot held closed is named in the body rather than left
    // for a customer to report.
    .with_spaces(spaces.clone())
    // §3.3: the peer columns being renamed, and what is held.
    .with_external(external_for_health)
    // 7d(b): `/security/events` reads a space's stream from **that space's**
    // database, because S4 routes it there. `spaces.pools()` is the door's
    // own resolver, which is the point: a second resolver here could route a
    // read somewhere the door does not, and then the record an owner is
    // shown is not the record their space keeps.
    .with_pools(spaces.pools().clone())
    .with_access_unread(access.clone())
    // 17t: `/health/ready`'s "blob store, when the program needs one"
    // check asks whether one is *attached*, not whether `ORDO_BLOB_STORE`
    // parsed — `blob_label` is `Some` only once `blob_from_env` produced a
    // working `BlobBinding` above.
    .with_blob_label(blob_label)
    .with_credential_labels(credential_labels)
    .with_warnings(warnings)
}

/// What enrolment, sharing, recovery and the second step add to the
/// sign-in routes.
fn wire_signin_routes(
    wired: &Wired<'_>,
    state: &Arc<crate::auth::AuthState>,
    for_signin: ForSignin,
    recovery_policy: &crate::recovery::RecoveryPolicy,
    second_factor: &crate::second_factors::SecondFactorConfig,
) -> Result<(), BootRefusal> {
    let Wired { boot, access, .. } = *wired;
    let Boot {
        pool, store_pool, ..
    } = boot;
    let ForSignin {
        enrolment_ops,
        members_for_hold,
        tenants_for_signup,
        share_for_auth,
        release_for_auth,
        links_for_auth,
        consent_for_auth,
    } = for_signin;
    // What enrolment adds to the sign-in routes: tickets, the admission a
    // sign-in that names a tenant runs, and the credential ops a forced
    // password change needs. They are the platform ops' own, so a ticket
    // redeemed at sign-in is the same store `std.space.createPerson` issued
    // into.
    let tickets = enrolment_ops
        .0
        .as_ref()
        .and_then(|a| a.tickets.clone())
        .or_else(|| enrolment_ops.1.as_ref().map(|c| c.tickets.clone()));
    state.wire_enrolment(crate::auth::Enrolment {
        tickets: tickets.clone(),
        admission: enrolment_ops.0.clone(),
        credentials: enrolment_ops.1.clone(),
    });
    // P4: a person's own list of tenants, read from the door's live
    // engine so a removal or a suspension is as absent here as there.
    {
        let live = access.clone();
        state.wire_spaces(Arc::new(crate::auth::spaces::TenantLister {
            engine: Arc::new(move || live.current().engine.clone()),
            pool: Some(pool.clone()),
        }));
    }
    if let Some(share) = share_for_auth {
        state.wire_sharing(share);
    }
    // 27aq: deleting one's own account, refused while any tenant's
    // release rule still holds the person.
    if let Some(release) = release_for_auth {
        let live = access.clone();
        // Whether, and when, a deleted account's data is removed: the app
        // developer's `ORDO_ACCOUNT_REMOVAL`, default never (2026-10-06).
        let removal =
            crate::account_removal::Removal::from_env().map_err(|detail| BootRefusal::Invalid {
                var: crate::account_removal::REMOVAL_ENV,
                detail,
            })?;
        state.wire_account(Arc::new(crate::auth::account::Accounts {
            release,
            engine: Arc::new(move || live.current().engine.clone()),
            removal,
        }));
    }
    if let Some(links) = links_for_auth {
        state.wire_links(links);
    }
    if let Some(consent) = consent_for_auth {
        state.wire_consent(consent);
    }
    if let Some(tenants) = tenants_for_signup {
        state.wire_signup(Arc::new(crate::self_serve::Signup::new(
            crate::self_serve::SelfServeStore::new(pool.clone()),
            tenants,
        )));
    }
    // Credential recovery (`plan-passkey-recovery.md`): its cases in
    // `$recovery`, its tickets in the enrolment tickets' store, its acts
    // in the door's own recorder and mirrored into each tenant the
    // person belongs to.
    // The factors' store, opened once: recovery removes them when it
    // completes and the second step reads and writes them.
    let second_store: Arc<dyn crate::second_factor_store::SecondFactorStore> = Arc::new(
        crate::second_factor_store::PgSecondFactorStore::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    if let Some(tickets) = tickets {
        wire_recovery(
            wired,
            state,
            tickets,
            recovery_policy,
            &second_store,
            &members_for_hold,
            &enrolment_ops,
        )?;
    }
    // The second step (`plan-second-factor.md`): its factors in
    // `$secondfactor`, a code-generating factor's secret sealed under the
    // deployment's own custody.
    wire_second_factors(wired, state, &second_store, second_factor);
    Ok(())
}

/// Credential recovery.
fn wire_recovery(
    wired: &Wired<'_>,
    state: &Arc<crate::auth::AuthState>,
    tickets: Arc<crate::tickets::Tickets>,
    recovery_policy: &crate::recovery::RecoveryPolicy,
    second_store: &Arc<dyn crate::second_factor_store::SecondFactorStore>,
    members_for_hold: &Option<Arc<crate::member_ops::MemberOps>>,
    enrolment_ops: &EnrolmentOps,
) -> Result<(), BootRefusal> {
    let Wired {
        boot,
        access,
        recovery_handle,
        ..
    } = *wired;
    let Boot {
        pool, store_pool, ..
    } = boot;
    let cases = crate::recovery::PgRecoveryStore::open_on(store_pool.clone())
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let door = access.clone();
    let door_for_hold = access.clone();
    let door_for_roles = access.clone();
    let codes = crate::recovery_codes::PgCodeStore::open_on(store_pool.clone())
        .map_err(|e| BootRefusal::Database(e.to_string()))?;
    let policy = recovery_policy.clone();
    let mut service = crate::recovery::Recovery::new(Arc::new(cases), tickets, policy.clone());
    // A recovery removes every second factor once it completes (owner,
    // 2026-09-29), and not when it is opened.
    service = service.with_settlement(Arc::new(crate::second_factors::RemoveSecondFactors {
        store: second_store.clone(),
        passkey: state.passkey.clone(),
        recorder: Some(access.recorder.clone()),
    }));
    // A contest puts back the sign-in settings a person can change
    // (second-step level, contact email) to their value when the
    // case opened (owner, 2026-10-25).
    {
        let mut settings: Vec<Arc<dyn crate::recovery_settings::PersonSetting>> = vec![Arc::new(
            crate::recovery_settings::SecondStepLevel(second_store.clone()),
        )];
        if let Some(emails) = state.contact().cloned() {
            settings.push(Arc::new(crate::recovery_settings::ContactEmailSetting {
                emails,
                runtime: tokio::runtime::Handle::current(),
            }));
        }
        let snapshots = crate::recovery_settings::PgSnapshots::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        service = service.with_settlement(Arc::new(crate::recovery_settings::RestoreSettings {
            snapshots: Arc::new(snapshots),
            settings,
            keep_secs: policy
                .contest_secs
                .saturating_mul(2)
                .saturating_add(90 * 86_400),
        }));
    }
    // A tenant that holds suspends a recovered person once the
    // recovery completes (R6).
    if let Some(members) = members_for_hold.clone() {
        service = service.with_settlement(Arc::new(crate::recovery_hold::HoldOnRecovery {
            members,
            tenants: crate::recovery_hold::TenantRecovery::new(pool.clone(), policy.hold_default),
            tenants_of: Box::new(move |person| {
                door_for_hold
                    .current()
                    .engine
                    .spaces_of(&ordo_identity::PrincipalId(person.to_string()))
                    .into_iter()
                    .map(|(space, _, _)| space.0)
                    .collect()
            }),
            runtime: tokio::runtime::Handle::current(),
        }));
    }
    // A tenant may switch recovery codes off for the people it created.
    if enrolment_ops.1.is_some() {
        service = service.with_codes_gate(Arc::new(crate::recovery_hold::TenantCodesGate {
            managed: crate::credential_ops::ManagedStore::new(pool.clone()),
            tenants: crate::recovery_hold::TenantRecovery::new(pool.clone(), policy.hold_default),
            runtime: tokio::runtime::Handle::current(),
        }));
    }
    // A person whose only sign-ins belong to an outside provider is
    // recovered by that provider, so no case is opened for them.
    let outside_dir: Arc<dyn ordo_identity::DirectoryStore> = Arc::new(
        crate::principal_directory::PgDirectoryStore::open_on(store_pool.clone())
            .map_err(|e| BootRefusal::Database(e.to_string()))?,
    );
    let recovery = Arc::new(
        service
            .with_directory(outside_dir)
            .with_recorder(access.recorder.clone())
            .with_codes(Arc::new(
                crate::recovery_codes::RecoveryCodes::new(Arc::new(codes))
                    .with_set_size(policy.codes_per_set),
            ))
            .with_tenants(Box::new(move |person| {
                door.current()
                    .engine
                    .spaces_of(&ordo_identity::PrincipalId(person.to_string()))
                    .into_iter()
                    .map(|(space, _, _)| space.0)
                    .collect()
            }))
            // A case about a tenant's owner reaches its managers.
            .with_roles(crate::recovery::roles_from(door_for_roles)),
    );
    // The deployment owner's recovery ops reach it through this
    // handle, and the sign-in routes through the auth state.
    let _ = recovery_handle.set(recovery.clone());
    state.wire_recovery(recovery);
    Ok(())
}

/// The second step.
fn wire_second_factors(
    wired: &Wired<'_>,
    state: &Arc<crate::auth::AuthState>,
    second_store: &Arc<dyn crate::second_factor_store::SecondFactorStore>,
    second_factor: &crate::second_factors::SecondFactorConfig,
) {
    let Wired {
        boot, redeem_hook, ..
    } = *wired;
    let Boot {
        keys,
        second_levels,
        ..
    } = boot;
    let factors = second_store.clone();
    let second = second_factor.clone();
    let factors_for_keys = factors.clone();
    let factors_for_policy = factors.clone();
    let totp = Arc::new(crate::second_factors::TotpMethod::new(
        factors.clone(),
        crate::second_factors::Sealer::new(keys.clone()),
        second.clone(),
    ));
    let mut methods = crate::second_factors::SecondFactors::new(second.clone())
        .with_levels(second_levels.clone())
        .with_store(factors_for_policy)
        .with_totp(totp);
    // The same backup codes recovery issues stand in for a lost factor.
    if let Some(codes) = state.recovery().and_then(|r| r.codes().cloned()) {
        methods = methods.with_backup(Arc::new(crate::second_factors::BackupCodeMethod::new(
            codes, factors, &second,
        )));
    }
    // A security key as a second factor needs the passkey provider: the
    // same verifier and the same `$passkey` table, told apart by role.
    if let Some(passkey) = state.passkey.clone() {
        methods = methods.with_key(Arc::new(crate::second_factors::SecurityKeyMethod::new(
            factors_for_keys,
            passkey,
            second.clone(),
        )));
    }
    state.wire_second_factors(Arc::new(methods));
    // A credential reset removes them too, when the person redeems it.
    let (hook_store, hook_passkey) = (second_store.clone(), state.passkey.clone());
    let _ = redeem_hook.set(Arc::new(move |principal: &str| {
        crate::second_factors::remove_all_for(hook_store.as_ref(), hook_passkey.as_ref(), principal)
    }));
}

/// The tenant catch-up and this node's row in `$nodes`.
struct NodeTracking {
    catchup: Arc<crate::tenant_forward::CatchUp>,
    node_status: Arc<crate::node_status::NodeStatus>,
}

/// The tenant catch-up, and what this node reports it serves.
fn track_node(
    wired: &Wired<'_>,
    apply_for_backfills: &Option<Arc<crate::apply_op::DeploymentOps>>,
) -> Result<NodeTracking, BootRefusal> {
    let Wired { boot, replica, .. } = *wired;
    let Boot { pool, spaces, .. } = boot;
    let catchup = crate::tenant_forward::CatchUp::new(spaces.clone(), pool.clone());
    if let Some(apply) = &apply_for_backfills {
        catchup.steps_with(apply.clone());
    }
    // What this node serves, in `$nodes`, so `ordo apply` can wait for it.
    let beat_secs = crate::settings_declared::NODE_BEAT.read()?;
    let node_status = crate::node_status::NodeStatus::new(
        pool.clone(),
        replica.clone(),
        Duration::from_secs(beat_secs),
    );
    catchup.report_to(node_status.clone());
    Ok(NodeTracking {
        catchup,
        node_status,
    })
}

/// The program's routines and the live set the workers read.
struct Routines {
    triggers: TriggerWiring,
    routines: Arc<crate::routines::LiveRoutines>,
}

/// The program's routines (checklist 12a).
fn routine_wiring(
    boot: &Boot<'_>,
    space: &SpaceId,
    mail: &Option<crate::mail::MailChannel>,
    functions: &crate::routines::FunctionSlot,
) -> Routines {
    let Boot {
        deployment, spaces, ..
    } = *boot;
    // The program's routines (checklist 12a). Empty wiring for a program
    // that declares none, so the trigger workers stay off and say why.
    let triggers = {
        let live = deployment.current();
        crate::routines::wiring(
            &live.fixture.schema,
            &live.version,
            spaces.clone(),
            &space.0,
            mail.is_some(),
            functions,
        )
    };
    let routines = Arc::new(crate::routines::LiveRoutines::following(
        triggers.clone(),
        spaces.clone(),
        space.0.clone(),
        mail.is_some(),
        functions.clone(),
    ));
    Routines { triggers, routines }
}

/// A person's own download.
fn own_download(
    wired: &Wired<'_>,
    delegable: &crate::delegable::DelegablePolicy,
) -> ordo_api::download::DownloadState {
    let Wired { boot, access, .. } = *wired;
    let deployment = boot.deployment;
    // A person's own download (owner ruling 2026-10-22). Off until the
    // program marks an op `download`; read from the live version per call.
    ordo_api::download::DownloadState::new(
        Arc::new(crate::own_download::ProgramDownload {
            deployment: deployment.clone(),
            stream: Some(access.recorder.clone()),
            now: Arc::new(now_secs),
        }),
        ordo_api::download::DownloadLimits::from_env(),
    )
    .open_to_delegated(delegable.opens(ordo_api::download::DOWNLOAD_NAME))
}

/// What backend functions are built from, read before the `Runtime`.
struct FunctionParts {
    pool_for_functions: Pool,
    secrets_for_functions: Arc<crate::secrets::SecretStore>,
    functions_deny: ordo_egress::DenyList,
    functions_settings: crate::functions::FnSettings,
    functions_blobs: Option<Arc<dyn ordo_api::BlobPort>>,
    functions_versions: Arc<Deployment>,
    functions_engine_cache: Option<std::path::PathBuf>,
}

/// Backend functions' settings.
fn prepare_functions(
    boot: &Boot<'_>,
    secrets: &Arc<crate::secrets::SecretStore>,
    blobs: &Option<ordo_api::blob::BlobState>,
) -> Result<FunctionParts, BootRefusal> {
    let Boot {
        pool, deployment, ..
    } = *boot;
    let pool_for_functions = pool.clone();
    let secrets_for_functions = secrets.clone();
    // The deny list mail and attestation use: the categories plus
    // `ORDO_EGRESS_DENY_CIDRS` and `ORDO_EGRESS_PRIVATE_HOSTS`.
    let functions_deny = {
        let env = |k: &str| std::env::var(k).ok();
        ordo_egress::DenyList::from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?
    };
    // `ORDO_FN_BODY_BYTES`, `ORDO_FN_BLOB_BYTES`,
    // `ORDO_FN_FETCH_BODY_BYTES` and `ORDO_FN_LOG_BLOCKED`: a call's body,
    // the bytes one call may read through `ctx.blob`, the body one `fetch`
    // may send, and whether a blocked outbound call goes to the security log.
    let functions_settings = {
        let env = |k: &str| std::env::var(k).ok();
        crate::functions::FnSettings::from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?
    };
    if let Some(note) = functions_settings.slots_note() {
        eprintln!("  {note}");
    }
    // A function reads files through the blob door's own port, as the
    // person calling. No store, no port: `ctx.blob` answers `blob_no_store`.
    let functions_blobs = blobs.as_ref().map(|b| b.port.clone());
    // Each tenant calls its own version's functions (`plan-versions.md`
    // §1.10): the runner asks the deployment which version serves it.
    let functions_versions = deployment.clone();
    // `ORDO_FN_CACHE_DIR`: where the compiled function engine is kept.
    let functions_engine_cache = {
        let env = |k: &str| std::env::var(k).ok();
        crate::functions::engine_cache_from_vars(&env)
            .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?
    };
    Ok(FunctionParts {
        pool_for_functions,
        secrets_for_functions,
        functions_deny,
        functions_settings,
        functions_blobs,
        functions_versions,
        functions_engine_cache,
    })
}

/// Backend functions, handed to the backfills.
fn build_functions(
    parts: FunctionParts,
    spaces: &Arc<crate::spaces::Spaces>,
    apply_for_backfills: &Option<Arc<crate::apply_op::DeploymentOps>>,
    stream: Arc<ordo_secevent::Recorder>,
) -> Arc<crate::functions::HostFunctions> {
    let FunctionParts {
        pool_for_functions,
        secrets_for_functions,
        functions_deny,
        functions_settings,
        functions_blobs,
        functions_versions,
        functions_engine_cache,
    } = parts;
    let functions = Arc::new(
        crate::functions::HostFunctions::new(
            ordo_fn::HostConfig {
                engine_cache: functions_engine_cache,
                ceilings: functions_settings.ceilings(),
                per_space: functions_settings.per_tenant,
                per_process: functions_settings.per_replica,
                ..ordo_fn::HostConfig::default()
            },
            crate::functions::FnTable::default(),
            spaces.clone(),
            pool_for_functions.clone(),
            crate::secrets::fn_fetch_sinking(
                secrets_for_functions.clone(),
                ordo_egress::TlsRoots::webpki(),
                functions_deny,
                functions_settings.fetch_limits(),
                pool_for_functions,
            ),
            secrets_for_functions,
        )
        .with_blobs(functions_blobs)
        .with_settings(functions_settings)
        .with_security_log(stream)
        .with_versions(functions_versions),
    );
    if let Some(apply) = &apply_for_backfills {
        let runner: Arc<dyn crate::backfill::BackfillFunctions> = functions.clone();
        let _ = apply.backfill_functions.set(runner);
        let _ = apply
            .spaces
            .set(spaces.clone() as Arc<dyn crate::deployment_ops::ServingNode>);
    }
    functions
}

/// What the startup log prints for the authentication surface.
fn auth_label(auth: Option<&AuthConfig>) -> Option<String> {
    auth.map(|a| {
        format!(
            "{} over $credential; session {}s, ceiling {}s; {}",
            a.methods.join(", "),
            a.session_secs,
            a.session_max_secs,
            if a.auto_onboard {
                "auto-onboard"
            } else {
                "invite-only"
            }
        ) + &a
            .email
            .as_ref()
            .map(|p| format!("; {}", p.describe()))
            .unwrap_or_default()
    })
}

/// What the startup log prints for passkeys.
fn passkey_label(auth: Option<&AuthConfig>) -> Option<String> {
    auth.and_then(|a| a.relying_party.as_ref()).map(|rp| {
        format!(
            "relying party {} ({}); {} origin(s) under it{}",
            rp.rp_id(),
            rp.name(),
            rp.origins().len(),
            if rp.related_origins().is_empty() {
                String::new()
            } else {
                format!(
                    ", {} related origin(s) on other domains (publish \
                         /.well-known/webauthn on {})",
                    rp.related_origins().len(),
                    rp.rp_id()
                )
            }
        )
    })
}

// ── the startup log ──────────────────────────────────────────────────────

impl Runtime {
    /// One block, once, on stdout, before the listener binds.
    ///
    /// The deployment's answer to *"what did you decide?"*, and it exists
    /// because every posture that is not "refuse to boot" is a silent
    /// difference between two deployments that otherwise look identical.
    ///
    /// **No secret, no derived secret, and no length of a secret.** Custody
    /// prints the provider kind and the current epoch — the same two facts
    /// `/health/deep` already discloses to an owner. The database line
    /// prints user, host and database, never whether a password was
    /// supplied: "password: set" is a fact about the environment of a
    /// process an attacker is already reading.
    pub fn print_startup(&self) {
        let custody = self.custody_label;
        let live = self.deployment.current();
        println!(
            "ordo-host {}  addr={}  space={}",
            env!("CARGO_PKG_VERSION"),
            self.cfg_addr,
            self.space.0
        );
        println!(
            "  database    {}@{}:{}/{}  pool={}  acquire={}ms  tls=off",
            self.pg.user,
            self.pg.host,
            self.pg.port,
            self.pg.db,
            self.pg.size,
            self.pg.acquire_timeout.as_millis()
        );
        let epoch = self
            .keys
            .current_epoch(&self.space)
            .map(|e| e.to_string())
            .unwrap_or_else(|_| "?".into());
        println!("  custody     {custody}  epoch={epoch}");
        println!(
            "  system      {}  ({})",
            crate::provision::SYSTEM_SPACE,
            self.system_space
        );
        // 17aa. One line per space the boot read, and a closed space gets
        // the remedies under it: an operator reading this log is the
        // operator who has to act, and a quarantine they have to go and
        // look up is a quarantine they find out about from a customer.
        for (name, verdict) in &self.reconciled {
            match verdict {
                crate::spaces::Reconciled::Served(c) => {
                    println!("  continuity  {name}: {c}")
                }
                // 17ac. Its own arm, because the remedy differs and a
                // remedy that does not fit the fault is worse than none:
                // an operator told to record a restore for a tenant that
                // was never created goes looking for a backup that does
                // not exist. `why()` carries the command for this one.
                crate::spaces::Reconciled::Unprovisioned { .. } => {
                    println!("  QUARANTINE  {name}: not served — {}", verdict.why());
                    println!(
                        "              the deployment is up and every other space is served; \
                         this one is refused until it exists."
                    );
                }
                other => {
                    println!("  QUARANTINE  {name}: not served — {}", other.why());
                    println!(
                        "              run:  ordo restore --record --space {name} --as <you> \
                         --source …"
                    );
                    println!(
                        "              if this database was restored on purpose; otherwise \
                         restore the missing suffix."
                    );
                    println!(
                        "              every other space is served, and this one is refused \
                         until the restore is recorded."
                    );
                }
            }
        }
        match live.report.as_deref() {
            Some(r) => println!(
                "  program     {}  ops={}  gate: {}",
                live.version,
                live.manifests.len(),
                r.summary()
            ),
            None => {
                // Without the identity service only a named owner may apply
                // the first program through the door.
                let door_takes_it = !self.deployment_owners.is_empty()
                    || matches!(
                        crate::identity_keys::IdentitySettings::from_env(),
                        Ok(Some(_))
                    );
                let run = if door_takes_it {
                    "Run `ordo apply <dir> --host <this deployment>`"
                } else {
                    "Name its owner in ORDO_DEPLOYMENT_OWNERS, restart and run `ordo apply <dir> \
                     --host <this deployment>`, or run `ordo apply <dir> --as <you> --direct`,"
                };
                println!(
                    "  program     (none): no program is applied, so the door refuses to serve \
                     the app (503). {run} and this node will swap it in"
                );
            }
        }
        println!("  door        identity tokens; delegations: registry present");
        match &self.auth_label {
            Some(l) => println!("  auth        {l}"),
            None => println!("  auth        none (ORDO_AUTH_METHODS is not set)"),
        }
        match &self.mail {
            Some(m) => println!("  mail        {}", m.label),
            None => println!("  mail        none (ORDO_MAIL_KIND is not set)"),
        }
        println!(
            "  platform    {}",
            self.deployment.platform_names().join(", ")
        );
        match &self.blob_label {
            Some(l) => println!("  blobs       {l}"),
            // Not a DISABLED line: for a program with no stored blob field
            // this is not a feature that is off, it is a feature the
            // program never asked for. A program that does ask does not
            // reach here at all — `assemble` refuses.
            None => println!("  blobs       no store configured (this program declares none)"),
        }
        println!(
            "  routines    {}",
            crate::routines::describe(&live.fixture.schema)
        );
        println!("  pausing     {}", crate::pause::current().describe());
        println!("  versions    {}", self.versions_line);
        println!(
            "  moving off  a revoked version, from inside a tenant: {}",
            crate::revoked_moves::current().describe()
        );
        println!("  delegable   {}", crate::delegable::current().describe());
        println!(
            "  profiles    {}",
            crate::access_template::current().describe()
        );
        println!(
            "  consent     {}",
            crate::consent::Settings::from_env()
                .map(|s| s.describe())
                .unwrap_or_else(|(var, e)| format!("{var}: {e}"))
        );
        println!(
            "  leaving     {}",
            crate::release_ops::describe_left_name(
                crate::release_ops::left_name_from_env()
                    .ok()
                    .flatten()
                    .as_deref()
            )
        );
        println!(
            "  accounts    {}",
            crate::account_removal::Removal::from_env()
                .unwrap_or_default()
                .describe()
        );
        println!(
            "  security    {}",
            crate::security_level::describe(crate::presence::current().level())
        );
        println!("  presence    {}", crate::presence::current().describe());
        if let Some(label) = &self.recovery_label {
            println!("  recovery    {label}");
        }
        if let Some(label) = &self.second_step_label {
            println!("  second step {label}");
        }
        match (&self.apex_domain, &self.passkey_label) {
            (_, Some(l)) => println!("  passkey     {l}"),
            (Some(d), None) => println!(
                "  apex        {d} (recorded; `passkey` is not in ORDO_AUTH_METHODS, so nothing uses it)"
            ),
            (None, None) => {}
        }
        for (name, why) in &self.disabled {
            println!("  DISABLED    {name:<16} — {why}");
        }
        let rule = self.metrics.alert_rule();
        println!(
            "  metrics     per-space series: {}   deny-alert: {} in {}s ({})",
            if self.metrics.per_space_series() {
                "on"
            } else {
                "off"
            },
            rule.threshold,
            rule.window_secs,
            if rule.configured {
                "configured"
            } else {
                "built-in default"
            }
        );
        println!(
            "  usage       ledger: {}   replica={}   flush={}s   rollup={}s",
            if self.metrics.usage_enabled() {
                "on"
            } else {
                "off (set ORDO_USAGE_LEDGER=on to turn it on)"
            },
            self.replica,
            self.usage_flush.as_secs(),
            self.usage_rollup.as_secs(),
        );
        // Last, so it is the line a deployment owner reads first in a
        // tail. The boot already said it on stderr; this is stdout's copy.
        for w in &self.warnings {
            println!("  WARNING     {}", w.warning());
        }
    }

    /// The door's signing secret. Not the field itself (kept private so an
    /// accidental `Debug`/log of `Runtime` cannot reach it) — a getter,
    /// for the one caller outside this module that needs it:
    /// `ordo dev`'s own save loop, which drives `Deployment::swap` directly
    /// rather than through the deploy channel and needs
    /// [`refresh_access`]'s same follow-up (`spawn_deploy_listener` is the
    /// other caller, and it is inside this module already).
    pub fn token_secret(&self) -> [u8; 32] {
        self.token_secret
    }

    /// The delegation registry `refresh_access` needs to rebuild the door.
    /// See [`Runtime::token_secret`] for why this is a getter rather than a
    /// public field.
    pub fn delegations(&self) -> Arc<crate::delegation::PgDelegationRegistry> {
        self.delegations.clone()
    }

    /// The invalidation bus, concrete. The public cache's tests reach it to
    /// stand in for a lost listener.
    pub fn pg_bus(&self) -> Arc<crate::invalidation::PgInvalidationBus> {
        self.pg_bus.clone()
    }
}

impl Runtime {
    /// Register the listeners, clock routines and run handler this
    /// deployment serves.
    ///
    /// Called before [`serve`], by a test or an embedder that wants other
    /// wiring than the program's. The binary does not call it: assembly
    /// already wired the program's routines (checklist 12a), and a program
    /// with none leaves `triggers.drain`, `triggers.batch` and
    /// `triggers.runner` disabled with the reason.
    /// A wiring set here is fixed: a version switch does not replace it.
    pub fn with_triggers(mut self, wiring: TriggerWiring) -> Runtime {
        self.routines = Arc::new(crate::routines::LiveRoutines::fixed(
            wiring.clone(),
            self.spaces.clone(),
        ));
        self.triggers = wiring;
        self
    }

    /// Start the workers without binding a socket.
    ///
    /// [`serve`] does this itself; this exists for the two callers that
    /// want the loops and not the door — `ordo dev`, and a test that
    /// registers a `RunHandler` (which is a Rust value, so there is no wire
    /// to register one over — which is exactly what makes it a seam).
    pub async fn start_workers(&self) -> Result<Arc<crate::supervisor::Supervisor>, BootRefusal> {
        start_supervisor(self).await
    }
}
