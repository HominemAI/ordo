//! The `PlatformOps` handle: its state, its `with_*` builders and its accessors.

use std::sync::Arc;

use ordo_api::ExecError;
use ordo_identity::delegation::DelegationRegistry;
use ordo_identity::grants::GrantRegistry;
use ordo_identity::AccessEngine;

/// The runtime state platform ops read, and the handler over it.
///
/// # Why the grant registry is not optional
///
/// §6 rule 4 requires `callersOf` to be **exhaustive**, and 8r's whole
/// history is that a surface answering confidently while omitting the token
/// column is worse than an absent one. A `None` here would make that state
/// reachable at runtime, so it is not representable: a deployment either
/// hands over a registry and serves the op, or hands over nothing and does
/// not register it, in which case the door answers as it does for every
/// name nobody registered. There is no third state and therefore no partial
/// answer to guard against.
pub struct PlatformOps {
    /// The same engine the door decides with. Shared rather than rebuilt:
    /// an audit surface computed from a second copy of the access state
    /// would answer about a deployment that is not the one serving.
    pub engine: Arc<AccessEngine>,
    pub grants: Arc<dyn GrantRegistry>,
    /// The delegation column's source. `None` is a deployment that records
    /// no delegations, and the column is then empty **because there is
    /// nothing in it** — not because it went unread. A deployment that
    /// records delegations and does not hand the registry over here would
    /// have `callersOf` omit exactly the callers acting as other people,
    /// which is the exhaustiveness failure 8r existed to close; the door's
    /// registry and this one are the same `Arc` in `IdentityAccess`'s
    /// deployment, so the two cannot come apart by accident.
    pub delegations: Option<Arc<dyn DelegationRegistry>>,
    /// Wall clock, injectable so a test can pin expiry and so the op reads
    /// the same clock the door does.
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The exit ops' state, when this deployment wired them.
    ///
    /// `Option`, and the same argument the grant registry makes above
    /// applies once more: a deployment either hands this over **and**
    /// registers the two specs, or hands over neither and the door answers
    /// for `std.space.export` exactly as it answers for any name nobody
    /// registered. The refusal below exists for the assembly that registers
    /// the specs and forgets the state, which is a bug in the deployment
    /// rather than a state a caller reaches on a correct one.
    pub exit: Option<Arc<crate::exit_ops::ExitOps>>,
    /// The attestation ops' state, on the same terms as `exit`: a deployment
    /// either wires this **and** registers the two specs, or wires neither.
    pub attest: Option<Arc<crate::attest_ops::AttestOps>>,
    /// The bucket op's state. Same shape and same reason as `exit`: a
    /// deployment that registers `std.space.attachBucket` and wires
    /// nothing for it is a bug in the deployment, not a state a caller
    /// reaches on a correct one.
    pub buckets: Option<Arc<crate::bucket_ops::BucketOps>>,
    /// 11-15: `std.space.reap`'s state. `None` is a deployment that
    /// registered the op and wired nothing, which `reap_ops` refuses.
    pub reap: Option<Arc<crate::reap_op::ReapOps>>,
    /// The membership commands' state (E3). `None` is a deployment that
    /// registered them and wired nothing, which `member_ops` refuses.
    pub members: Option<Arc<crate::member_ops::MemberOps>>,
    /// Leaving a tenant (27aq). `None` is a deployment that registered
    /// `std.space.leave` and wired nothing, which the op refuses.
    pub release: Option<Arc<crate::release_ops::ReleaseOps>>,
    /// The password give and the reset's state (E6). `None` is a deployment
    /// with no authentication, and the ops then refuse by saying so.
    pub credentials: Option<Arc<crate::credential_ops::CredentialOps>>,
    /// Admission policy's state (E4).
    pub admission: Option<Arc<crate::admission::Admission>>,
    /// The tenants' own CORS origins (`design-public-path.md` §8).
    pub origins: Option<Arc<crate::tenant_origins::TenantOriginMap>>,
    /// A tenant's list of the calling spaces of other deployments it lets
    /// in (`crate::space_grantees`).
    pub grantees: Option<Arc<crate::space_grantees::SpaceGrantees>>,
    /// Sharing's state (G2). `None` is a deployment with no authentication,
    /// where an invitation has nobody to be redeemed by.
    pub share: Option<Arc<crate::share_ops::ShareOps>>,
    /// Open share links' state (L1 to L3). `None` where sharing is not wired.
    pub links: Option<Arc<crate::share_links::ShareLinks>>,
    /// Invitations' state (24e). `None` is a deployment with no
    /// authentication, where an invitation has nobody to be redeemed by.
    pub invite: Option<Arc<crate::invite_ops::InviteOps>>,
    /// The deployment owner's recovery and succession ops (R5). `None` is an
    /// assembly that registered them and wired nothing, which they refuse.
    pub identity: Option<Arc<crate::identity_ops::IdentityOps>>,
    /// The self-serve provisioning setting's state (P2).
    pub self_serve: Option<Arc<crate::self_serve::SelfServeOps>>,
    /// The guest sign-in setting's state (`plan-auth-federated.md` §7A).
    pub guest: Option<Arc<crate::auth::guest::GuestOps>>,
    /// The session policy layers ([`crate::session_policy`]).
    pub session_policy: Option<Arc<crate::session_policy::SessionPolicies>>,
    /// The password slowdown's layers ([`crate::guess_limits`]).
    pub guess_limits: Option<Arc<crate::guess_limits::GuessLimits>>,
    /// The touches tenants may choose, and their choices
    /// ([`crate::tenant_touches`]). `None` where nothing wired them.
    pub touches: Option<Arc<crate::tenant_touches::TouchOps>>,
    /// The email requirement's state ([`crate::contact_email`]).
    pub contact: Option<Arc<crate::contact_email::ContactEmails>>,
    /// What a tenant's deletion does to identities (E7). `None` leaves them
    /// as they were, which is a deployment with no `$managed` table.
    pub identities: Option<Arc<crate::tenant_identities::TenantIdentities>>,
    /// The deploy door's state (18l). Same shape and same reason as
    /// `exit`: a deployment that registers `std.deployment.apply` and
    /// wires nothing for it is a bug in the deployment, not a state a
    /// caller reaches on a correct one.
    pub apply: Option<Arc<crate::apply_op::DeploymentOps>>,
    /// The ops between Ordo deployments (`plan-federation-grants.md` §4,
    /// step G4): a granter's grant and recorded uses, and registering this
    /// deployment's grantee key.
    pub peer: Option<Arc<crate::peer_ops::PeerOps>>,
    /// The clone ops' state (`plan-versions.md` §3.4): the deploy door's,
    /// the deployment's keys, and who opens a clone.
    pub clones: Option<Arc<crate::clones::CloneOps>>,
    /// `std.space.create`'s state. Separate from [`Self::apply`] and not
    /// folded into it, though both are deployment-scoped and both are
    /// owner-only: applying a program needs a pool, and minting a tenant
    /// needs a pool **and the `KeyProvider`**, so one struct would hand
    /// the deploy path a custody handle it has no business holding.
    pub tenants: Option<Arc<crate::tenant_ops::TenantOps>>,
    /// Pausing a tenant (27ar): the four ops' state, and the register the
    /// pause gate reads. `None` is a deployment with no gate, where the
    /// four ops refuse by saying so.
    pub pause: Option<Arc<crate::pause::PauseOps>>,
    /// Where the live engine is read from, when the door can replace its
    /// engine. `None` reads `engine` above, which is right for every
    /// assembly whose engine is built once.
    ///
    /// The binary rebuilds its door on a program swap
    /// (`crate::runtime::SwappableAccess`), and the rebuilt door carries a
    /// **new** `AccessEngine`. An `Arc` captured at boot would then be the
    /// previous version's engine: `callersOf` would answer from manifest pins
    /// and memberships the door no longer decides with. A source read on
    /// every call keeps the audit surface on the engine that is serving.
    pub engine_source: Option<Arc<dyn Fn() -> Arc<AccessEngine> + Send + Sync>>,
    /// The tenants' own sign-in providers (`plan-tenant-providers.md`). Set
    /// once, after the authentication state that shares them is built.
    /// Absent, the four ops refuse naming the setting.
    pub tenant_connections: std::sync::OnceLock<Arc<crate::tenant_providers::TenantConnections>>,
    /// The consent ceremony (11-4b): review, approve, decline, list and
    /// revoke. `None` is an assembly that registered the five ops and wired
    /// nothing, which they refuse.
    pub consent: Option<Arc<crate::consent::Ceremony>>,
    /// A tenant's own access profile and groups (27ah). `None` is an
    /// assembly that registered the ops and wired nothing, which they
    /// refuse.
    pub profiles: Option<Arc<crate::profile_ops::ProfileOps>>,
    /// Observed op cost's state ([`crate::observed_cost`]). `None` is an
    /// assembly that registered the op and wired nothing, which it refuses.
    pub observed_cost: Option<Arc<crate::observed_cost::ObservedCostOps>>,
    /// Console keys' state ([`crate::console_keys`], G14). `None` is an
    /// assembly with no sign-in, which the three ops refuse naming the
    /// setting.
    pub console_keys: Option<Arc<crate::console_keys::ConsoleKeyOps>>,
    /// API keys under a grant ([`crate::grant_keys`]). `None` is an
    /// assembly that registered the ops and wired nothing, which they refuse.
    pub grant_keys: Option<Arc<crate::grant_keys::GrantKeyOps>>,
    /// The app secrets ([`crate::secrets`]). `None` is an assembly that
    /// registered the ops and wired nothing, which they refuse.
    pub secrets: Option<Arc<crate::secrets::SecretOps>>,
    /// Function runs and their logs ([`crate::fn_runs`]). `None` is an
    /// assembly that registered the ops and wired nothing, which they refuse.
    pub fn_runs: Option<Arc<crate::fn_runs::FnRunOps>>,
    /// Pruning, log cursors and routine runs ([`crate::command_log_ops`]).
    /// `None` is an assembly that registered the ops and wired nothing,
    /// which they refuse.
    pub command_log: Option<Arc<crate::command_log_ops::CommandLogOps>>,
    /// The list of tenants' state ([`crate::fleet`], G4). `None` is an
    /// assembly that registered the op and wired nothing, which it says.
    pub tenant_list: Option<Arc<crate::fleet::TenantListOps>>,
    /// The deployment's settings ([`crate::settings`], G7). `None` is an
    /// assembly that registered the op and wired nothing, which it says.
    pub settings: Option<Arc<crate::settings::SettingsOps>>,
    /// The quotas ([`crate::quotas::QuotaOps`], G9). `None` is an assembly
    /// that registered the ops and wired nothing, which they say.
    pub quotas: Option<Arc<crate::quotas::QuotaOps>>,
    /// The deployment's security record ([`crate::security_record`], G8).
    /// `None` is an assembly that registered the op and wired nothing.
    pub security_record: Option<Arc<crate::security_record::SecurityRecordOps>>,
    /// The named owners' first apply, before `members` exists
    /// ([`crate::first_program`]). `None` where the deployment names nobody.
    pub first_program: Option<Arc<crate::first_program::FirstProgram>>,
}

/// The state a deployment wired for an op surface, or the refusal for an
/// assembly that registered the surface and wired nothing for it:
/// "this deployment registered {registered} and wired no state {for_what}".
///
/// That is a bug in the assembly, not a state a caller reaches on a correct
/// one, so the refusal is internal. Every "wired no state" message in
/// `PlatformOps` is built here; `for_what` carries the pronoun and any reason.
pub(super) fn wired<'a, T: ?Sized>(
    slot: &'a Option<Arc<T>>,
    registered: &str,
    for_what: &str,
) -> Result<&'a T, ExecError> {
    slot.as_deref().ok_or_else(|| {
        ExecError::internal(format!(
            "this deployment registered {registered} and wired no state {for_what}"
        ))
    })
}

/// The state a deployment wired, or a tenant refusal saying which setting
/// it lacks. For surfaces whose state is absent by configuration (no
/// sign-in), not by an assembly bug; `why` is the whole message.
pub(super) fn configured<'a, T: ?Sized>(
    slot: &'a Option<Arc<T>>,
    why: &'static str,
) -> Result<&'a T, ExecError> {
    slot.as_deref()
        .ok_or_else(|| ExecError::new(ordo_api::ErrorCode::TenantRefused, why))
}

impl PlatformOps {
    /// Read the engine the door decides with on every call, rather than the
    /// one handed to [`PlatformOps::new`]. For an assembly that swaps its
    /// door; see the field's doc.
    pub fn with_engine_source(
        mut self,
        source: Arc<dyn Fn() -> Arc<AccessEngine> + Send + Sync>,
    ) -> PlatformOps {
        self.engine_source = Some(source);
        self
    }

    /// The engine to answer from: the live one when a source is wired.
    pub(crate) fn engine(&self) -> Arc<AccessEngine> {
        match &self.engine_source {
            Some(source) => source(),
            None => self.engine.clone(),
        }
    }

    pub fn new(
        engine: Arc<AccessEngine>,
        grants: Arc<dyn GrantRegistry>,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> PlatformOps {
        PlatformOps {
            engine,
            grants,
            now,
            delegations: None,
            exit: None,
            attest: None,
            buckets: None,
            reap: None,
            members: None,
            release: None,
            admission: None,
            origins: None,
            grantees: None,
            share: None,
            links: None,
            invite: None,
            identity: None,
            self_serve: None,
            guest: None,
            session_policy: None,
            guess_limits: None,
            touches: None,
            contact: None,
            identities: None,
            credentials: None,
            apply: None,
            peer: None,
            clones: None,
            tenants: None,
            pause: None,
            engine_source: None,
            tenant_connections: std::sync::OnceLock::new(),
            consent: None,
            profiles: None,
            observed_cost: None,
            console_keys: None,
            grant_keys: None,
            secrets: None,
            fn_runs: None,
            command_log: None,
            tenant_list: None,
            settings: None,
            quotas: None,
            security_record: None,
            first_program: None,
        }
    }

    /// Wire the named owners' first apply.
    pub fn with_first_program(
        mut self,
        first: Arc<crate::first_program::FirstProgram>,
    ) -> PlatformOps {
        self.first_program = Some(first);
        self
    }

    /// Wire a tenant's own profile and groups (27ah).
    pub fn with_profiles(mut self, profiles: Arc<crate::profile_ops::ProfileOps>) -> PlatformOps {
        self.profiles = Some(profiles);
        self
    }

    /// Wire the consent ceremony (11-4b).
    pub fn with_consent(mut self, consent: Arc<crate::consent::Ceremony>) -> PlatformOps {
        self.consent = Some(consent);
        self
    }

    /// Wire pausing (27ar): the four ops, and the gate every op call passes
    /// through in [`PlatformExecutor`].
    pub fn with_pause(mut self, pause: Arc<crate::pause::PauseOps>) -> PlatformOps {
        self.pause = Some(pause);
        self
    }

    pub(super) fn pause_ops(&self) -> Result<&crate::pause::PauseOps, ExecError> {
        wired(&self.pause, "the pause ops", "for them")
    }

    /// Give the audit surface the delegation registry the door consults, so
    /// the fifth via can be answered from the same rows the door decides on.
    pub fn with_delegations(mut self, registry: Arc<dyn DelegationRegistry>) -> PlatformOps {
        self.delegations = Some(registry);
        self
    }

    /// Wire the exit ops. A builder rather than a fourth argument, so a
    /// deployment that serves only `callersOf` needs no change.
    pub fn with_exit(mut self, exit: Arc<crate::exit_ops::ExitOps>) -> PlatformOps {
        self.exit = Some(exit);
        self
    }

    /// Wire the attestation ops.
    pub fn with_attest(mut self, attest: Arc<crate::attest_ops::AttestOps>) -> PlatformOps {
        self.attest = Some(attest);
        self
    }

    pub(super) fn attest(&self) -> Result<&crate::attest_ops::AttestOps, ExecError> {
        wired(
            &self.attest,
            "an attestation op",
            "for it; the two go together, because an attestation surface that answers \
             partially is worse than one that is not there",
        )
    }

    /// Wire the bucket op. Same builder shape and same reason: a
    /// deployment that serves no blobs needs no change.
    pub fn with_buckets(mut self, buckets: Arc<crate::bucket_ops::BucketOps>) -> PlatformOps {
        self.buckets = Some(buckets);
        self
    }

    pub(super) fn buckets(&self) -> Result<&crate::bucket_ops::BucketOps, ExecError> {
        // The run of spaces in this message is a line continuation lost in an
        // earlier edit. It is kept as it is: the text is what callers see.
        wired(
            &self.buckets,
            "`std.space.attachBucket`",
            "                 for it — a storage-custody op that answers partially is worse than one                  that is not there",
        )
    }

    /// Wire the deploy door (18l). Same builder shape: a deployment that
    /// serves no control plane needs no change.
    pub fn with_apply(mut self, apply: Arc<crate::apply_op::DeploymentOps>) -> PlatformOps {
        self.apply = Some(apply);
        self
    }

    /// Wire the ops between Ordo deployments (step G4).
    pub fn with_peer(mut self, peer: Arc<crate::peer_ops::PeerOps>) -> PlatformOps {
        self.peer = Some(peer);
        self
    }

    /// Wire the clone ops (`plan-versions.md` §3.4).
    pub fn with_clones(mut self, clones: Arc<crate::clones::CloneOps>) -> PlatformOps {
        self.clones = Some(clones);
        self
    }

    pub fn with_tenants(mut self, tenants: Arc<crate::tenant_ops::TenantOps>) -> PlatformOps {
        self.tenants = Some(tenants);
        self
    }

    pub fn with_release(mut self, release: Arc<crate::release_ops::ReleaseOps>) -> PlatformOps {
        self.release = Some(release);
        self
    }

    pub(super) fn release_ops(&self) -> Result<&crate::release_ops::ReleaseOps, ExecError> {
        wired(&self.release, "std.space.leave", "for it")
    }

    pub fn with_members(mut self, members: Arc<crate::member_ops::MemberOps>) -> PlatformOps {
        self.members = Some(members);
        self
    }

    pub(super) fn member_ops(&self) -> Result<&crate::member_ops::MemberOps, ExecError> {
        wired(
            &self.members,
            "the membership commands",
            "for them, and a door that accepts a member and admits nobody is worse than one \
             that is not there",
        )
    }

    pub fn with_share(mut self, share: Arc<crate::share_ops::ShareOps>) -> PlatformOps {
        self.share = Some(share);
        self
    }

    pub fn with_links(mut self, links: Arc<crate::share_links::ShareLinks>) -> PlatformOps {
        self.links = Some(links);
        self
    }

    pub(super) fn link_ops(&self) -> Result<&crate::share_links::ShareLinks, ExecError> {
        configured(
            &self.links,
            "this deployment has no authentication configured (ORDO_AUTH_METHODS), so a \
             share link has nothing to open it with",
        )
    }

    pub fn with_observed_cost(
        mut self,
        ops: Arc<crate::observed_cost::ObservedCostOps>,
    ) -> PlatformOps {
        self.observed_cost = Some(ops);
        self
    }

    /// Wire `std.deployment.settings` (G7).
    pub fn with_settings(mut self, ops: Arc<crate::settings::SettingsOps>) -> PlatformOps {
        self.settings = Some(ops);
        self
    }

    /// Wire `std.deployment.tenants` (G4).
    pub fn with_tenant_list(mut self, ops: Arc<crate::fleet::TenantListOps>) -> PlatformOps {
        self.tenant_list = Some(ops);
        self
    }

    /// Wire `std.deployment.securityEvents` (G8).
    pub fn with_security_record(
        mut self,
        ops: Arc<crate::security_record::SecurityRecordOps>,
    ) -> PlatformOps {
        self.security_record = Some(ops);
        self
    }

    /// Wire `std.deployment.quotas` and `setQuota` (G9).
    pub fn with_quotas(mut self, ops: Arc<crate::quotas::QuotaOps>) -> PlatformOps {
        self.quotas = Some(ops);
        self
    }

    pub fn with_console_keys(
        mut self,
        ops: Arc<crate::console_keys::ConsoleKeyOps>,
    ) -> PlatformOps {
        self.console_keys = Some(ops);
        self
    }

    pub fn with_grant_keys(mut self, ops: Arc<crate::grant_keys::GrantKeyOps>) -> PlatformOps {
        self.grant_keys = Some(ops);
        self
    }

    pub fn with_secrets(mut self, ops: Arc<crate::secrets::SecretOps>) -> PlatformOps {
        self.secrets = Some(ops);
        self
    }

    pub fn with_fn_runs(mut self, ops: Arc<crate::fn_runs::FnRunOps>) -> PlatformOps {
        self.fn_runs = Some(ops);
        self
    }

    pub fn with_command_log(
        mut self,
        ops: Arc<crate::command_log_ops::CommandLogOps>,
    ) -> PlatformOps {
        self.command_log = Some(ops);
        self
    }

    pub fn with_self_serve(mut self, ops: Arc<crate::self_serve::SelfServeOps>) -> PlatformOps {
        self.self_serve = Some(ops);
        self
    }

    pub fn with_guest(mut self, ops: Arc<crate::auth::guest::GuestOps>) -> PlatformOps {
        self.guest = Some(ops);
        self
    }

    pub fn with_contact(mut self, ops: Arc<crate::contact_email::ContactEmails>) -> PlatformOps {
        self.contact = Some(ops);
        self
    }

    pub fn with_session_policy(
        mut self,
        ops: Arc<crate::session_policy::SessionPolicies>,
    ) -> PlatformOps {
        self.session_policy = Some(ops);
        self
    }

    pub fn with_guess_limits(mut self, ops: Arc<crate::guess_limits::GuessLimits>) -> PlatformOps {
        self.guess_limits = Some(ops);
        self
    }

    pub fn with_touches(mut self, ops: Arc<crate::tenant_touches::TouchOps>) -> PlatformOps {
        self.touches = Some(ops);
        self
    }

    pub fn with_invite(mut self, invite: Arc<crate::invite_ops::InviteOps>) -> PlatformOps {
        self.invite = Some(invite);
        self
    }

    pub(super) fn invite_ops(&self) -> Result<&crate::invite_ops::InviteOps, ExecError> {
        configured(
            &self.invite,
            "this deployment has no authentication configured (ORDO_AUTH_METHODS), so an \
             invitation has nobody to be redeemed by",
        )
    }

    pub(super) fn share_ops(&self) -> Result<&crate::share_ops::ShareOps, ExecError> {
        configured(
            &self.share,
            "this deployment has no authentication configured (ORDO_AUTH_METHODS), so a \
             share has nobody to be redeemed by",
        )
    }

    pub fn with_identities(
        mut self,
        identities: Arc<crate::tenant_identities::TenantIdentities>,
    ) -> PlatformOps {
        self.identities = Some(identities);
        self
    }

    pub fn with_identity(mut self, identity: Arc<crate::identity_ops::IdentityOps>) -> PlatformOps {
        self.identity = Some(identity);
        self
    }

    pub(super) fn identity_ops(&self) -> Result<&crate::identity_ops::IdentityOps, ExecError> {
        configured(
            &self.identity,
            "this deployment has no credential recovery configured (it needs passkey \
             authentication, ORDO_AUTH_METHODS)",
        )
    }

    pub fn with_admission(mut self, admission: Arc<crate::admission::Admission>) -> PlatformOps {
        self.admission = Some(admission);
        self
    }

    pub fn with_origins(
        mut self,
        origins: Arc<crate::tenant_origins::TenantOriginMap>,
    ) -> PlatformOps {
        self.origins = Some(origins);
        self
    }

    pub fn with_space_grantees(
        mut self,
        grantees: Arc<crate::space_grantees::SpaceGrantees>,
    ) -> PlatformOps {
        self.grantees = Some(grantees);
        self
    }

    pub(super) fn admission_ops(&self) -> Result<&crate::admission::Admission, ExecError> {
        wired(&self.admission, "the admission ops", "for them")
    }

    pub fn with_credentials(
        mut self,
        credentials: Arc<crate::credential_ops::CredentialOps>,
    ) -> PlatformOps {
        self.credentials = Some(credentials);
        self
    }

    pub(super) fn credential_ops(
        &self,
    ) -> Result<&crate::credential_ops::CredentialOps, ExecError> {
        configured(
            &self.credentials,
            "this deployment has no authentication configured (ORDO_AUTH_METHODS), so it \
             holds no credentials for a tenant to give or reset",
        )
    }

    pub fn with_reap(mut self, reap: Arc<crate::reap_op::ReapOps>) -> PlatformOps {
        self.reap = Some(reap);
        self
    }

    pub(super) fn reap_ops(&self) -> Result<&crate::reap_op::ReapOps, ExecError> {
        wired(
            &self.reap,
            "`std.space.reap`",
            "for it — an op that releases resources and answers partially is worse than one \
             that is not there",
        )
    }

    /// The door reads which tenants are dev branches, so a deployment admin
    /// opens one (`crate::branches`, `clones::CloneAccess`).
    pub(super) async fn refresh_branch_access(&self) {
        if let (Some(clones), Some(apply)) = (&self.clones, &self.apply) {
            if let Err(e) = clones.access.refresh(&apply.pool).await {
                eprintln!("branches: the door's register was not read again ({e})");
            }
        }
    }

    pub(super) fn tenant_ops(&self) -> Result<&crate::tenant_ops::TenantOps, ExecError> {
        wired(
            &self.tenants,
            "`std.space.create`",
            "for it — a door that accepts a tenant and creates nothing is worse than one \
             that is not there",
        )
    }

    pub(super) fn apply_ops(&self) -> Result<&crate::apply_op::DeploymentOps, ExecError> {
        wired(
            &self.apply,
            "`std.deployment.apply`",
            "for it — a deploy door that answers partially is worse than one that is not \
             there",
        )
    }

    /// This deployment's client to other deployments' doors (step G4),
    /// once the runtime has built it: the ops that check a program's
    /// `peer` blocks are handed it. Unset, a program with a `peer` block is
    /// refused naming the settings.
    pub fn peers(&self) -> Option<&crate::peer_client::PeerClient> {
        self.peer.as_ref()?.client.get().map(|c| c.as_ref())
    }

    pub(super) fn exit(&self) -> Result<&crate::exit_ops::ExitOps, ExecError> {
        wired(
            &self.exit,
            "an exit op",
            "for it — the two go together, because an exit op that answers partially is \
             worse than one that is not there",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ordo_api::ErrorCode;
    use ordo_identity::grants::{GrantError, GrantRecord, NewGrant};
    use ordo_identity::principal::{GrantId, PrincipalId, SpaceId, Timestamp};

    struct NoGrants;

    #[async_trait]
    impl GrantRegistry for NoGrants {
        async fn record(&self, _: &NewGrant) -> Result<(), GrantError> {
            Ok(())
        }
        async fn revoke(&self, _: &SpaceId, _: &GrantId, _: Timestamp) -> Result<(), GrantError> {
            Ok(())
        }
        async fn callers_of(
            &self,
            _: &SpaceId,
            _: &str,
            _: Timestamp,
        ) -> Result<Vec<GrantRecord>, GrantError> {
            Ok(Vec::new())
        }
        async fn grants_of(
            &self,
            _: &SpaceId,
            _: &PrincipalId,
        ) -> Result<Vec<GrantRecord>, GrantError> {
            Ok(Vec::new())
        }
        async fn is_live(
            &self,
            _: &SpaceId,
            _: &GrantId,
            _: Timestamp,
        ) -> Result<bool, GrantError> {
            Ok(true)
        }
    }

    fn unwired() -> PlatformOps {
        PlatformOps::new(
            Arc::new(AccessEngine::new()),
            Arc::new(NoGrants),
            Arc::new(|| 0),
        )
    }

    /// The text of an unwired surface's refusal is what an operator reads,
    /// so building it in one place must leave it byte for byte as it was.
    #[test]
    fn unwired_refusals_keep_their_exact_text() {
        let ops = unwired();

        let pause = ops.pause_ops().err().expect("no pause state is wired");
        assert_eq!(pause.code, ErrorCode::Internal);
        assert_eq!(
            pause.message,
            "this deployment registered the pause ops and wired no state for them"
        );

        let attest = ops.attest().err().expect("no attestation state is wired");
        assert_eq!(
            attest.message,
            "this deployment registered an attestation op and wired no state for it; the \
             two go together, because an attestation surface that answers partially is \
             worse than one that is not there"
        );

        // The run of spaces is in today's text, and is kept.
        let buckets = ops.buckets().err().expect("no bucket state is wired");
        assert_eq!(
            buckets.message,
            format!(
                "this deployment registered `std.space.attachBucket` and wired no state{}for \
                 it — a storage-custody op that answers partially is worse than one{}that is \
                 not there",
                " ".repeat(18),
                " ".repeat(18),
            )
        );

        let links = ops.link_ops().err().expect("no share-link state is wired");
        assert_eq!(links.code, ErrorCode::TenantRefused);
        assert_eq!(
            links.message,
            "this deployment has no authentication configured (ORDO_AUTH_METHODS), so a \
             share link has nothing to open it with"
        );
    }
}
