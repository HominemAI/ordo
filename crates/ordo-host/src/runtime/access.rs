//! The door, rebuildable: `SwappableAccess`, and the refresh that rebuilds
//! it after a version swap.

use std::sync::{Arc, RwLock};

use ordo_api::{AccessChecker, AccessDecision};
use ordo_exec::Pool;

use crate::deploy::Deployment;
use crate::metrics::Metrics;

use super::config::BootRefusal;
use super::door::door_from;

// ── the door, rebuildable ────────────────────────────────────────────────

/// The versions one door was built over, held weakly.
type BuiltOver = Arc<[std::sync::Weak<crate::deploy::Loaded>]>;

thread_local! {
    /// The space of the last denial [`SwappableAccess::check`] gave on this
    /// thread, and whether the door that gave it predated the version
    /// serving that space. [`AccessChecker::behind`] is asked right after,
    /// on the same thread with no await between, and reads it: a rebuild
    /// that installs between the two must not turn a stale door's denial
    /// into `access_denied` (reported fix new-ops-denied-during-rebuild).
    static DENIED_BY_STALE_DOOR: std::cell::RefCell<Option<(String, bool)>> =
        const { std::cell::RefCell::new(None) };
}

/// The access checker the binary mounts: [`crate::IdentityAccess`] behind a
/// lock, so a program swap can install a freshly built one.
///
/// A swap changes what the ops *are*, and the engine deploys a manifest pin
/// per op — a capability grant pins, per op, the manifest it consented to,
/// so a program whose op discloses more must kill the grant rather than
/// inherit it. A door built once at boot would keep pinning the manifests
/// of a version it stopped serving, which is the quiet direction: the
/// grants that should have died are the ones that survive.
///
/// The recorder is **shared across rebuilds**, because the security drain
/// holds the one this door writes denials into. A rebuilt door with a fresh
/// recorder would be a door whose denials reach no database at all.
pub struct SwappableAccess {
    inner: RwLock<Arc<crate::IdentityAccess>>,
    /// Whether a space still has key custody, given to every door
    /// installed ([`crate::IdentityAccess::custody`]).
    custody: std::sync::OnceLock<Arc<crate::CustodyProbe>>,
    /// The register of staging clones every door installed is given.
    clones: std::sync::OnceLock<Arc<crate::clones::CloneAccess>>,
    /// **The spaces whose members could not be read when this door was
    /// built** (18d T5), as `(space, reason)`.
    ///
    /// Held beside the door because it is a property *of that door*: the
    /// engine serving right now was built without those tenants' members,
    /// so no request naming one is allowed until a rebuild. A verified
    /// caller is answered `server_busy`, not `access_denied`
    /// ([`AccessChecker::behind`], reported fix
    /// pool-exhaustion-reads-as-denied). A rebuild replaces both together, which is the same
    /// argument that put the recorder and the deny list here.
    ///
    /// Read by `/health/ready`, which merges it with the resolver's
    /// quarantine register so an operator sees **one** per-tenant list.
    /// Before T5 this lived only in a line printed at boot, so a tenant
    /// the door could not build was invisible to every surface an
    /// operator actually watches.
    unread: RwLock<Vec<(String, String)>>,
    /// **The spaces this door serves from their last good member list**
    /// because their database could not be read for a passing reason
    /// (owner, 2026-10-27), as `(space, note)`. Replaced with the door, as
    /// [`Self::unread`] is, and shown beside it on `/health/ready`.
    kept_stale: RwLock<Vec<(String, String)>>,
    /// **The spaces a rebuild for a change in them failed to install**
    /// (reported fix tenant-access-lags-after-join). The door serving now
    /// predates that change, so a person just admitted is not in it. Each is
    /// answered `server_busy` rather than `access_denied`
    /// ([`AccessChecker::behind`]) until a rebuild installs. Emptied by
    /// every rebuild that installs: its build took in every newer read.
    failed: RwLock<std::collections::BTreeSet<String>>,
    /// Of [`Self::unread`], the spaces whose database could not be read.
    read_failed: RwLock<std::collections::BTreeSet<String>>,
    /// Of [`Self::unread`], the spaces closed because their pinned version
    /// was not loaded when the door was built. A version that loads after
    /// that serves them at once, and [`AccessChecker::behind`] asks
    /// [`Self::deployment`] again rather than this list (reported fix
    /// versions-background-busy-flake: a stranger was answered
    /// `server_busy` while the tenant's members were served).
    unserved: RwLock<std::collections::BTreeSet<String>>,
    /// The deployment, asked whether a closed tenant is served now. Set once.
    deployment: std::sync::OnceLock<Arc<Deployment>>,
    /// **The versions the door serving now was built over**, held weakly
    /// so the door keeps no version loaded. A tenant served a version not
    /// in it (one loaded, or swapped in, after the door was built) is
    /// behind: the door has no policy for that version's ops, and its
    /// verified callers are answered `server_busy` until the rebuild that
    /// follows the load installs (reported fix
    /// new-ops-denied-during-rebuild). `None` until the boot wires it.
    /// Written under [`Self::inner`]'s write lock, so a reader holding its
    /// read lock sees the pair of one install.
    built_over: RwLock<Option<BuiltOver>>,
    /// The one recorder, held so a rebuild can reinstall it.
    pub recorder: Arc<ordo_secevent::Recorder>,
    /// The one session deny list, held for the same reason and a sharper
    /// one: a rebuilt door without it is a door that **forgets every
    /// logout** the moment somebody deploys. A revoked session would come
    /// back with the next `ordo apply`, which is the quiet direction: the
    /// deployment looks healthy and the tokens somebody ended are honoured
    /// again.
    pub revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    /// The second-step levels, reinstalled on every door a rebuild makes for
    /// the reason the deny list is: a rebuilt door that forgot them would stop
    /// asking a tenant's requirement of the very next session.
    second_step: std::sync::OnceLock<Arc<crate::second_factors::SecondStepLevels>>,
    /// The deployment's own space, given to every door installed.
    console_home: std::sync::OnceLock<String>,
    /// The identity service's keys, given to every door installed.
    identity_keys: std::sync::OnceLock<Arc<crate::identity_keys::IdentityKeys>>,
    peer: std::sync::OnceLock<Arc<crate::peer_door::PeerDoor>>,
    /// The last read of every tenant database, behind the lock that makes
    /// rebuilds one at a time. See [`crate::directory::Cache`].
    directory: tokio::sync::Mutex<crate::directory::Cache>,
    /// The own tenants being set up, as `TenantOps` holds them, so a call
    /// into one by the person it is for is answered `tenant_not_ready`.
    /// Set once by the runtime; unset, nobody is told it.
    not_ready: std::sync::OnceLock<Arc<crate::tenant_setup::NotReady>>,
    /// Who has a verified email address, and which ops the app developer
    /// requires one for ([`crate::contact_email`]). Set once; unset,
    /// nothing is required.
    contact: std::sync::OnceLock<Arc<crate::contact_email::ContactEmails>>,
    /// Which program version serves each tenant (`plan-versions.md` §1.7),
    /// given to the engine of every door installed, so a share made in a
    /// tenant is pinned to, and judged by, that tenant's version.
    tenant_versions: std::sync::OnceLock<ordo_identity::access::TenantVersions>,
    /// The grants a move killed (`crate::grant_kills`), given to the engine
    /// of every door installed.
    killed_grants: std::sync::OnceLock<ordo_identity::access::KilledGrants>,
    /// The custody the named owners' rows are written under, set with them
    /// ([`Self::wire_named_owners`]).
    owner_keys: std::sync::OnceLock<Arc<dyn ordo_crypto::KeyProvider>>,
    /// Whether the door serving now was built before `members` existed, from
    /// the named owners ([`crate::first_program`]). Written under
    /// [`Self::inner`]'s write lock, with the door it describes.
    before_members: std::sync::atomic::AtomicBool,
}

impl SwappableAccess {
    /// Give the door the owners the deployment names, and the custody their
    /// rows are written under. `before_members` says whether the boot's door
    /// was built from them. Once, at boot, before any rebuild.
    pub(super) async fn wire_named_owners(
        &self,
        named: Option<crate::first_program::NamedOwners>,
        keys: Arc<dyn ordo_crypto::KeyProvider>,
        before_members: bool,
    ) {
        self.directory.lock().await.name_owners(named);
        let _ = self.owner_keys.set(keys);
        self.before_members
            .store(before_members, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the door serving now was built before `members` existed.
    pub fn before_members(&self) -> bool {
        self.before_members
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Give the door that is serving, and every door installed after it,
    /// the grants a move killed. Once.
    pub fn wire_killed_grants(&self, killed: ordo_identity::access::KilledGrants) {
        if self.killed_grants.set(killed.clone()).is_ok() {
            self.current().engine.set_killed_grants(killed);
        }
    }

    /// Give the door that is serving, and every door installed after it,
    /// the tenants' versions. Once.
    pub fn wire_tenant_versions(&self, versions: ordo_identity::access::TenantVersions) {
        if self.tenant_versions.set(versions.clone()).is_ok() {
            self.current().engine.set_tenant_versions(versions);
        }
    }

    /// Give the door the email requirement. Once.
    pub fn wire_contact(&self, contact: Arc<crate::contact_email::ContactEmails>) {
        let _ = self.contact.set(contact);
    }

    /// Give the door the own tenants being set up. Once.
    pub fn wire_not_ready(&self, held: Arc<crate::tenant_setup::NotReady>) {
        let _ = self.not_ready.set(held);
    }

    /// Give the door that is serving, and every door installed after it, the
    /// second-step levels. Once.
    pub fn wire_second_step(&self, levels: Arc<crate::second_factors::SecondStepLevels>) {
        if self.second_step.set(levels.clone()).is_ok() {
            self.current().wire_second_step(levels);
        }
    }

    /// Give the door that is serving, and every door installed after it,
    /// the identity service's keys. Once.
    pub fn wire_identity_keys(&self, keys: Arc<crate::identity_keys::IdentityKeys>) {
        if self.identity_keys.set(keys.clone()).is_ok() {
            self.current().wire_identity_keys(keys);
        }
    }

    /// The door for other deployments, when wired.
    pub fn peer(&self) -> Option<&Arc<crate::peer_door::PeerDoor>> {
        self.peer.get()
    }

    /// Give the door that is serving, and every door installed after it,
    /// the door for other deployments (step G3). Once.
    pub fn wire_peer(&self, peer: Arc<crate::peer_door::PeerDoor>) {
        if self.peer.set(peer.clone()).is_ok() {
            self.current().wire_peer(peer);
        }
    }

    /// Give the door that is serving, and every door installed after it,
    /// the custody probe. Once.
    pub fn wire_custody(&self, probe: Arc<crate::CustodyProbe>) {
        if self.custody.set(probe.clone()).is_ok() {
            self.current().wire_custody(probe);
        }
    }

    /// Give the door that is serving, and every door installed after it,
    /// the deployment's own space. Once.
    pub fn wire_console_home(&self, home: &str) {
        if self.console_home.set(home.to_string()).is_ok() {
            self.current().wire_console_home(home);
        }
    }

    /// Give the door that is serving, and every door installed after it,
    /// the register of staging clones (`plan-versions.md` §3.4). Once.
    pub fn wire_clones(&self, access: Arc<crate::clones::CloneAccess>) {
        if self.clones.set(access.clone()).is_ok() {
            self.current().wire_clones(access);
        }
    }

    /// The register of staging clones, when it is wired.
    pub fn clones(&self) -> Option<Arc<crate::clones::CloneAccess>> {
        self.clones.get().cloned()
    }

    pub fn new(door: crate::IdentityAccess) -> SwappableAccess {
        SwappableAccess {
            custody: std::sync::OnceLock::new(),
            clones: std::sync::OnceLock::new(),
            second_step: std::sync::OnceLock::new(),
            console_home: std::sync::OnceLock::new(),
            identity_keys: std::sync::OnceLock::new(),
            peer: std::sync::OnceLock::new(),
            recorder: door.stream.clone(),
            revocations: door.revocations.clone(),
            inner: RwLock::new(Arc::new(door)),
            unread: RwLock::new(Vec::new()),
            kept_stale: RwLock::new(Vec::new()),
            failed: RwLock::new(Default::default()),
            read_failed: RwLock::new(Default::default()),
            unserved: RwLock::new(Default::default()),
            deployment: std::sync::OnceLock::new(),
            built_over: RwLock::new(None),
            directory: tokio::sync::Mutex::new(crate::directory::Cache::default()),
            not_ready: std::sync::OnceLock::new(),
            contact: std::sync::OnceLock::new(),
            tenant_versions: std::sync::OnceLock::new(),
            killed_grants: std::sync::OnceLock::new(),
            owner_keys: std::sync::OnceLock::new(),
            before_members: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// What the door that is serving was built without. See the field.
    pub fn unread(&self) -> Vec<(String, String)> {
        self.unread.read().expect("door lock").clone()
    }

    /// The spaces served from their last good member list. See the field.
    pub fn kept_stale(&self) -> Vec<(String, String)> {
        self.kept_stale.read().expect("door lock").clone()
    }

    /// Set how long a space's last good member list is served through a
    /// passing failure ([`crate::directory::STALE_GRACE_SETTING`]). Zero
    /// denies at once. Called at boot, before any rebuild.
    pub async fn set_stale_grace(&self, grace: std::time::Duration) {
        let mut cache = self.directory.lock().await;
        let mut fresh = crate::directory::Cache::with_grace(grace);
        fresh.name_owners(cache.named_owners().cloned());
        *cache = fresh;
    }

    /// Tests only: the door's cache fails every fresh tenant read as a
    /// passing (`Some(true)`) or lasting (`Some(false)`) error, or stops.
    pub async fn force_read_failure(&self, passing: Option<bool>) {
        self.directory.lock().await.force_failure(passing);
    }

    /// Tests only: hold every rebuild of the door until the guard drops,
    /// as a slow rebuild over many tenants would.
    pub async fn hold_rebuilds(&self) -> tokio::sync::MutexGuard<'_, crate::directory::Cache> {
        self.directory.lock().await
    }

    /// Tests only: move the door's cache clock forward.
    pub async fn advance_cache_clock(&self, by: std::time::Duration) {
        self.directory.lock().await.advance(by);
    }

    /// Record what the door about to be installed could not read.
    ///
    /// Separate from [`Self::install`] rather than folded into it,
    /// because `install` is also reached by callers that build a door
    /// from a single pool and have nothing to say here, and a parameter
    /// they all had to pass as empty would be a parameter somebody
    /// eventually passes wrongly.
    pub(super) fn note_unread(
        &self,
        unread: Vec<(String, String)>,
        unserved: Vec<(String, String)>,
    ) {
        *self.read_failed.write().expect("door lock") =
            unread.iter().map(|(s, _)| s.clone()).collect();
        *self.unserved.write().expect("door lock") =
            unserved.iter().map(|(s, _)| s.clone()).collect();
        let mut all = unread;
        all.extend(unserved);
        *self.unread.write().expect("door lock") = all;
    }

    /// Give the door the deployment, asked whether a tenant closed when
    /// the door was built is served now. Once.
    pub fn wire_deployment(&self, deployment: Arc<Deployment>) {
        let _ = self.deployment.set(deployment);
    }

    /// Record the versions the door serving now was built over. The boot
    /// door is built over the active version alone.
    pub fn note_built_over(&self, versions: &[Arc<crate::deploy::Loaded>]) {
        *self.built_over.write().expect("door lock") =
            Some(versions.iter().map(Arc::downgrade).collect());
    }

    /// The door serving now and the versions it was built over, as one
    /// install left them.
    fn door_and_over(&self) -> (Arc<crate::IdentityAccess>, Option<BuiltOver>) {
        let inner = self.inner.read().expect("door lock");
        let over = self.built_over.read().expect("door lock").clone();
        (inner.clone(), over)
    }

    /// Whether a door built over `over` was built before the version that
    /// serves `space` now loaded. False when that is not known.
    fn predates_version_of(&self, over: Option<&BuiltOver>, space: &str) -> bool {
        let Some(over) = over else {
            return false;
        };
        let Some(serving) = self.deployment.get().and_then(|d| d.serving(space)) else {
            return false;
        };
        !over
            .iter()
            .any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(&serving)))
    }

    /// Whether the door serving now was built over the version that serves
    /// `space`. Until it is, a caller the door would deny there is answered
    /// `server_busy` ([`AccessChecker::behind`]), so a version having loaded
    /// is not yet a door that answers for it (reported fix
    /// versions-label-server-busy-flake).
    pub fn built_over_version_of(&self, space: &str) -> bool {
        let (_, over) = self.door_and_over();
        !self.predates_version_of(over.as_ref(), space)
    }

    pub fn current(&self) -> Arc<crate::IdentityAccess> {
        self.inner.read().expect("door lock").clone()
    }

    /// Whether the door that last denied a call into `space` on this
    /// thread was built before the version serving it loaded. Asked of the
    /// door serving now when no such denial is held.
    fn denied_by_stale_door(&self, space: &str) -> bool {
        let held = DENIED_BY_STALE_DOOR.with(|d| d.borrow_mut().take());
        match held {
            Some((denied_in, stale)) if denied_in == space => stale,
            _ => {
                let (_, over) = self.door_and_over();
                self.predates_version_of(over.as_ref(), space)
            }
        }
    }

    fn install(
        &self,
        door: crate::IdentityAccess,
        over: &[Arc<crate::deploy::Loaded>],
        before_members: bool,
    ) {
        if let Some(levels) = self.second_step.get() {
            door.wire_second_step(levels.clone());
        }
        if let Some(home) = self.console_home.get() {
            door.wire_console_home(home);
        }
        if let Some(probe) = self.custody.get() {
            door.wire_custody(probe.clone());
        }
        if let Some(keys) = self.identity_keys.get() {
            door.wire_identity_keys(keys.clone());
        }
        if let Some(peer) = self.peer.get() {
            door.wire_peer(peer.clone());
        }
        if let Some(versions) = self.tenant_versions.get() {
            door.engine.set_tenant_versions(versions.clone());
        }
        if let Some(killed) = self.killed_grants.get() {
            door.engine.set_killed_grants(killed.clone());
        }
        if let Some(clones) = self.clones.get() {
            door.wire_clones(clones.clone());
        }
        // The door and the versions it was built over change together.
        let mut inner = self.inner.write().expect("door lock");
        self.note_built_over(over);
        self.before_members
            .store(before_members, std::sync::atomic::Ordering::SeqCst);
        *inner = Arc::new(door);
    }
}

/// Every method forwards to the door that is serving, but the 3 that read
/// what this type holds: `behind`, `not_ready` and `email_required`. The
/// trait requires all of them, so a gate this wrapper forgets does not
/// compile. `tests/delegation.rs` pins the token gate through this type.
#[async_trait::async_trait]
impl AccessChecker for SwappableAccess {
    fn check(&self, token: &str, space: &str, op: &str) -> AccessDecision {
        let (door, over) = self.door_and_over();
        let decision = door.check(token, space, op);
        if matches!(decision, AccessDecision::Deny) {
            let stale = self.predates_version_of(over.as_ref(), space);
            DENIED_BY_STALE_DOOR.with(|d| *d.borrow_mut() = Some((space.to_string(), stale)));
        }
        decision
    }

    async fn token_gate(&self, token: &str, op: &str) -> ordo_api::TokenGate {
        self.current().token_gate(token, op).await
    }

    fn token_known(&self, token: &str) -> bool {
        self.current().token_known(token)
    }

    fn caller_kind(&self, token: &str) -> ordo_api::CallerKind {
        self.current().caller_kind(token)
    }

    fn record_refusal(
        &self,
        token: Option<&str>,
        space: Option<&str>,
        op: &str,
        why: ordo_api::DoorRefusal,
    ) {
        self.current().record_refusal(token, space, op, why)
    }

    fn anonymous_space(&self) -> Option<String> {
        self.current().anonymous_space()
    }

    fn presence_required(&self, token: &str, space: &str, op: &str) -> bool {
        self.current().presence_required(token, space, op)
    }

    fn versions_disagree(&self, token: &str, space: &str, op: &str) -> Option<String> {
        self.current().versions_disagree(token, space, op)
    }

    fn grant_killed(&self, token: &str, space: &str, op: &str) -> Option<String> {
        self.current().grant_killed(token, space, op)
    }

    fn peer_refused(&self, token: &str, space: &str, op: &str) -> Option<ordo_api::PeerRefused> {
        self.current().peer_refused(token, space, op)
    }

    fn peer_chain(&self, token: &str) -> Vec<String> {
        self.current().peer_chain(token)
    }

    fn peer_from(&self, token: &str) -> Option<String> {
        self.current().peer_from(token)
    }

    /// A tenant still being set up answers its own person `tenant_not_ready`
    /// (owner, 2026-10-21). Anyone else, a share grant and a delegation
    /// included, keeps the door's uniform denial.
    /// The member list for `space` is behind its database: its last read
    /// failed ([`Self::unread`]) or a rebuild for a change in it failed
    /// ([`Self::failed`]). Answered for a verified, live token only, so a
    /// caller with no valid token keeps the uniform denial.
    fn behind(&self, token: &str, space: &str) -> bool {
        // A tenant closed for a version not loaded then is asked about
        // again: once its version loads, its members are served, and a
        // stranger gets the uniform denial too.
        let closed = self.unserved.read().expect("door lock").contains(space)
            && !self.deployment.get().is_some_and(|d| d.serves(space));
        let listed = closed
            || self.read_failed.read().expect("door lock").contains(space)
            || self.failed.read().expect("door lock").contains(space)
            || self.denied_by_stale_door(space);
        if !listed {
            return false;
        }
        let door = self.current();
        let now = ordo_identity::Timestamp((door.now)());
        let Ok(claims) = ordo_identity::verify(&door.key, token, now) else {
            return false;
        };
        if let (Some(session), Some(revocations)) =
            (claims.session.as_ref(), door.revocations.as_ref())
        {
            if revocations.is_revoked(&session.id)
                || revocations.principal_ended(&claims.principal, session.started_at)
            {
                return false;
            }
        }
        true
    }

    fn not_ready(&self, token: &str, space: &str) -> Option<u64> {
        let held = self.not_ready.get()?;
        let wanted = held.principal_of(space)?;
        let door = self.current();
        let now = ordo_identity::Timestamp((door.now)());
        let claims = ordo_identity::verify(&door.key, token, now).ok()?;
        if claims.capability.is_some() || claims.delegation.is_some() {
            return None;
        }
        if let (Some(session), Some(revocations)) =
            (claims.session.as_ref(), door.revocations.as_ref())
        {
            if revocations.is_revoked(&session.id)
                || revocations.principal_ended(&claims.principal, session.started_at)
            {
                return None;
            }
        }
        (claims.principal.0 == wanted).then(|| held.retry_secs())
    }

    /// A signed-in person without a verified email address, calling an op
    /// the app developer requires one for (owner ruling 2026-10-22). A
    /// share link's or a delegated token is never asked: it is not the
    /// person signing in.
    async fn email_required(
        &self,
        token: &str,
        _principal: &str,
        op: &str,
    ) -> Option<ordo_api::EmailGate> {
        let contact = self.contact.get()?;
        let door = self.current();
        let now = ordo_identity::Timestamp((door.now)());
        let claims = ordo_identity::verify(&door.key, token, now).ok()?;
        if claims.capability.is_some() || claims.delegation.is_some() || claims.session.is_none() {
            return None;
        }
        // The token's person, never a member id the engine resolved.
        contact.gate(&claims.principal.0, op).await
    }
}

/// Rebuild the access engine from the version now serving, and install it.
///
/// **Not optional after a swap that changes what is dispatchable.** The
/// engine pins a manifest per op (`spawn_deploy_listener`'s own comment:
/// "a swap changes the ops, and the engine pins a manifest per op"), so a
/// swap without this follow-up leaves the door refusing every op the new
/// version added or changed — `access_denied`, indistinguishable at the
/// wire from a caller who never had permission, because the engine simply
/// has no policy for a name it was built without. `spawn_deploy_listener`
/// runs this inline for a second process's `ordo apply`; `ordo dev`
/// (`plan-dev-loop.md` D3) is the other caller, and its swap is
/// `Deployment::swap` called directly rather than reached through the
/// deploy channel, but the property it needs is identical.
pub async fn refresh_access(
    deployment: &Deployment,
    pool: &Pool,
    token_secret: &[u8; 32],
    metrics: &Arc<Metrics>,
    access: &SwappableAccess,
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    credentials: &Arc<dyn ordo_exec::route::DbCredentials>,
) -> Result<(), BootRefusal> {
    let wiring = AccessRebuild {
        deployment,
        pool,
        token_secret,
        metrics,
        access,
        delegations,
        credentials,
    };
    rebuild_access(wiring, crate::directory::Scope::All).await
}

/// [`refresh_access`] after a change to one space: reads that space's
/// database again and takes every other tenant database from the cache
/// (reported fix slow-passkey-signup). A new tenant and a membership change
/// come here.
#[allow(clippy::too_many_arguments)]
pub async fn refresh_access_for(
    deployment: &Deployment,
    pool: &Pool,
    token_secret: &[u8; 32],
    metrics: &Arc<Metrics>,
    access: &SwappableAccess,
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    credentials: &Arc<dyn ordo_exec::route::DbCredentials>,
    space: &str,
) -> Result<(), BootRefusal> {
    let wiring = AccessRebuild {
        deployment,
        pool,
        token_secret,
        metrics,
        access,
        delegations,
        credentials,
    };
    rebuild_access(wiring, crate::directory::Scope::Space(space)).await
}

/// What a rebuild of the door needs.
struct AccessRebuild<'a> {
    deployment: &'a Deployment,
    pool: &'a Pool,
    token_secret: &'a [u8; 32],
    metrics: &'a Arc<Metrics>,
    access: &'a SwappableAccess,
    delegations: Arc<crate::delegation::PgDelegationRegistry>,
    credentials: &'a Arc<dyn ordo_exec::route::DbCredentials>,
}

/// Every pinned tenant this node does not serve, with why: its version is
/// not loaded here, and it is not waiting for a swap that would serve it.
fn unserved_spaces(d: &Deployment) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = d
        .pins()
        .by_space
        .keys()
        .filter_map(|space| match d.for_space(space) {
            Ok(_) => None,
            Err(u) => Some((
                space.clone(),
                format!(
                    "it is pinned to version {}, which this node does not serve; it is closed \
                     until it moves",
                    u.version
                ),
            )),
        })
        .collect();
    out.sort();
    out
}

/// The named owners' rows, once `members` exists.
async fn write_named_owners(
    w: &AccessRebuild<'_>,
    cache: &crate::directory::Cache,
) -> Result<(), BootRefusal> {
    let (Some(named), Some(keys)) = (cache.named_owners(), w.access.owner_keys.get()) else {
        return Ok(());
    };
    let done = crate::provision::ensure_deployment_owners(
        w.pool,
        keys.as_ref(),
        &named.home,
        &named.principals,
        Some(w.access.recorder.as_ref()),
        super::now_secs(),
    )
    .await
    .map_err(BootRefusal::SystemSpace)?;
    super::credentials::report_deployment_owners(done, &named.home);
    Ok(())
}

/// One rebuild. The dials happen first, with no lock held. The cache is
/// then locked until the new door is installed, so two rebuilds install in
/// the order they built and the later one holds every newer read. The
/// program is read under the lock too, so a rebuild for a member change
/// cannot install the version a deploy just replaced.
async fn rebuild_access(
    w: AccessRebuild<'_>,
    scope: crate::directory::Scope<'_>,
) -> Result<(), BootRefusal> {
    let started = std::time::Instant::now();
    // The calling spaces each tenant let in are read with the memberships
    // (`plan-federation-service-spaces.md` I3): a row another replica
    // turned off refuses here from this rebuild on. With them, the API keys
    // and the serving grants, which no call reads.
    if let Some(peer) = w.access.peer.get() {
        peer.reload_held().await;
    }
    let template = w.pool.config();
    let reads = crate::directory::prefetch(w.pool, w.credentials.as_ref(), &template, scope).await;
    let mut cache = w.access.directory.lock().await;
    let live = w.deployment.current();
    let others = w.deployment.others();
    // Named, so the engine holds each version's ops as it declares them
    // (`plan-versions.md` §1.7).
    let served = crate::Served {
        active: Some(live.version.clone()),
        others: others
            .iter()
            .map(|l| (l.version.clone(), l.fixture.clone()))
            .collect(),
    };
    let mut over = vec![live.clone()];
    over.extend(others.iter().cloned());
    let mut built = crate::directory::build_directory_served(
        &mut cache,
        reads,
        &live.fixture,
        &served,
        w.pool,
        w.credentials.as_ref(),
        &template,
    )
    .await
    .map_err(BootRefusal::Engine);
    // **The build that first finds `members`** writes the named owners' rows
    // and reads again before anything is installed. So the owners the door
    // served until now own the deployment from this door on, with no restart
    // and whether or not the apply activated anything.
    if w.access.before_members() && built.as_ref().is_ok_and(|d| !d.before_members) {
        let written = write_named_owners(&w, &cache).await;
        built = match written {
            Ok(()) => crate::directory::build_directory_served(
                &mut cache,
                crate::directory::Reads::none(),
                &live.fixture,
                &served,
                w.pool,
                w.credentials.as_ref(),
                &template,
            )
            .await
            .map_err(BootRefusal::Engine),
            Err(e) => Err(e),
        };
    }
    let directory = match built {
        Ok(d) => d,
        Err(e) => {
            // The door serving now predates the change this rebuild was
            // for. Its space answers `server_busy` until one installs,
            // never `access_denied` (reported fix
            // tenant-access-lags-after-join).
            if let crate::directory::Scope::Space(space) = scope {
                w.access
                    .failed
                    .write()
                    .expect("door lock")
                    .insert(space.to_string());
            }
            return Err(e);
        }
    };
    let (dialled, databases) = (directory.dialled, directory.databases);
    let kept = directory.kept_stale.clone();
    let before_members = directory.before_members;
    let (door, unread) = door_from(
        directory,
        w.pool,
        w.token_secret,
        w.metrics,
        w.access.recorder.clone(),
        w.delegations,
        w.access.revocations.clone(),
    );
    w.access.install(door, &over, before_members);
    // A tenant pinned to a version this node does not serve (one a release
    // no longer loads, §2.8) is closed: its verified callers are answered
    // `server_busy`, never `access_denied`, and `/health/ready` names it.
    // Until its version loads: the door asks again then
    // ([`SwappableAccess::unserved`]).
    // Together with the door they describe, so the two can never be one
    // rebuild apart.
    w.access.note_unread(unread, unserved_spaces(w.deployment));
    *w.access.kept_stale.write().expect("door lock") = kept;
    w.access.failed.write().expect("door lock").clear();
    drop(cache);
    let ms = started.elapsed().as_millis();
    // A rebuild for one space is named, so a slow sign-up can be read off
    // the log. The tick's rebuild is named only when it was slow.
    if matches!(scope, crate::directory::Scope::Space(_)) || ms >= 1_000 {
        println!(
            "door: rebuilt over {databases} tenant database(s), {dialled} read again, in {ms} ms"
        );
    }
    Ok(())
}
