//! What every `/auth` route is given: [`AuthState`], the [`Enrolment`] it is
//! wired with later, and the shared handle a router holds.
//!
//! A leaf: it names no route and no handler, so a handler that takes the
//! state does not reach the router. The types its fields hold live in leaves
//! of their own.

use std::sync::{Arc, Mutex};

use axum::response::Response;
use ordo_identity::directory::Directory;
use ordo_identity::oidc::OidcProvider;
use ordo_identity::Timestamp;
use ordo_identity::{token, ProviderRegistry, TokenKey};
use serde_json::{json, Value};

use super::accounts::Accounts;
use super::ceremony_json::timeout_ms;
use super::guest_setting::Guests;
use super::human::HumanCheck;
use super::linking::Linking;
use super::reply::refused;
use super::tenant_lister::TenantLister;
use crate::tenant_providers::TenantConnections;

/// `ORDO_AUTH_METHODS_MAX_AGE` when unset: how long a page or a shared cache
/// may keep `GET /auth/methods`'s answer, in seconds.
pub const DEFAULT_METHODS_MAX_AGE: u64 = 60;

/// How long a hand-off code lives when `ORDO_AUTH_HANDOFF_SECS` is unset.
pub const DEFAULT_HANDOFF_SECS: u64 = crate::settings_declared::HANDOFF.default();

/// What enrolment adds to the sign-in routes: the tickets a person redeems,
/// the admission a sign-in that names a tenant runs, and the credential ops
/// a forced password change needs.
///
/// Set once, after the platform ops are built, because those ops are built
/// after the auth state and hold the same stores. Absent, the routes behave
/// as they did before enrolment existed: no ticket is honoured, no tenant is
/// joined, no password change is forced.
#[derive(Default)]
pub struct Enrolment {
    pub tickets: Option<Arc<crate::tickets::Tickets>>,
    pub admission: Option<Arc<crate::admission::Admission>>,
    pub credentials: Option<Arc<crate::credential_ops::CredentialOps>>,
}

/// Everything the two routes need, held together because a deployment that
/// has one of these and not the others cannot answer at all.
///
/// The directory is behind a `Mutex` because `sign_in` takes it by mutable
/// reference: onboarding writes. Take it with [`AuthState::lock_directory`],
/// never `directory.lock()`: a Postgres directory does its I/O while the lock
/// is held.
pub struct AuthState {
    pub registry: ProviderRegistry,
    pub directory: Mutex<Directory>,
    /// The deny list [`logout`](super::logout) writes and [`refresh`](super::refresh) reads, **the same
    /// one the door consults** (`IdentityAccess::revocations`). Two stores
    /// would be a logout the door never hears about, which is a logout that
    /// did not happen.
    ///
    /// `None` is a deployment with no logout: the route answers
    /// `auth_unconfigured` rather than pretending to have ended a session.
    /// A session that cannot be recorded as ended must not be reported as
    /// ended, because the client discards the token and believes it is
    /// safe.
    pub revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    /// **The same key `IdentityAccess` verifies with.** A deployment that
    /// mints under one key and verifies under another authenticates
    /// nobody, and does it silently: every token is well formed and every
    /// check refuses it.
    pub token_key: TokenKey,
    /// How long a minted token is good for.
    pub session_secs: u64,
    /// How long a session may be continued by [`refresh`](super::refresh) before a ceremony
    /// is required again, counted from the sign-in.
    pub session_max_secs: u64,
    /// Staying signed in across a reload (`ORDO_REMEMBER`,
    /// [`crate::renewal`]). `None` sets no renewal cookie and honours none.
    pub remember: Option<Arc<crate::renewal::Remember>>,
    /// How long sessions last, in three layers ([`crate::session_policy`]).
    /// `None` is the deployment's values alone: `session_secs`,
    /// `session_max_secs` and the renewal setting.
    pub policy: Option<Arc<crate::session_policy::SessionPolicies>>,
    /// The always-on slowdown after wrong passwords, per account
    /// ([`crate::guess_limits`]). In memory with Ordo's defaults until a
    /// deployment gives it the shared one, so it is never off by omission.
    pub guess: Arc<crate::guess_limits::GuessLimits>,
    /// `ORDO_AUTH_METHODS_MAX_AGE`: the `max-age` of `GET /auth/methods`.
    pub methods_max_age: u64,
    /// Wall clock, injectable so a test can pin it, matching
    /// `IdentityAccess::now`. The clock is an input here for the same
    /// reason it is there: an expiry a caller could outrun by lying about
    /// the time is not an expiry.
    pub now: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Where the routes write what they decide: the security stream the
    /// door already writes to. The caller is told one thing and the stream
    /// is told why (`security-logging-design.md` §3). `None` records
    /// nothing, which is a test harness and never a deployment.
    pub recorder: Option<Arc<ordo_secevent::Recorder>>,
    /// The open-ceremony table, held so the supervisor's sweep can delete
    /// what expired. The passkey provider files its challenges here.
    pub ceremonies: Option<Arc<dyn ordo_identity::CeremonyStore>>,
    /// The passkey provider, typed: registration, step-up and the
    /// `/.well-known/webauthn` document need the concrete type, which the
    /// registry's trait object cannot give. The **same** provider the
    /// registry holds. `None` when `passkey` is not a method.
    pub passkey: Option<Arc<ordo_identity::PasskeyProvider>>,
    /// The Postgres deny list, concrete, so the supervisor can re-read it on
    /// a timer. The **same** store `revocations` holds.
    pub session_store: Option<Arc<crate::sessions::PgSessionRevocations>>,
    /// Tickets, admission and credential ops. See [`Enrolment`].
    pub(super) enrolment: std::sync::OnceLock<Enrolment>,
    /// Credential recovery. Set once, with the tickets it redeems.
    pub(super) recovery: std::sync::OnceLock<Arc<crate::recovery::Recovery>>,
    /// Built-in provisioning on sign-up (P2): the setting, the limits and the
    /// tenant a sign-in is given. Set once. Absent, nothing is provisioned.
    pub(super) signup: std::sync::OnceLock<Arc<crate::self_serve::Signup>>,
    /// Where `GET /auth/spaces` reads a person's tenants from (P4).
    pub(super) spaces: std::sync::OnceLock<Arc<TenantLister>>,
    /// Sharing between tenants (G3, G4, G5): what accept, window and leave
    /// need. Set once. Absent, the share routes answer the one refusal.
    pub(super) sharing: std::sync::OnceLock<Arc<crate::share_ops::ShareOps>>,
    /// Open share links (L2): what `POST /auth/link` opens with. Set once.
    pub(super) links: std::sync::OnceLock<Arc<crate::share_links::ShareLinks>>,
    /// The second step and its methods. Set once. Absent, no sign-in owes one.
    pub(super) second_factors: std::sync::OnceLock<Arc<crate::second_factors::SecondFactors>>,
    /// Deleting one's own account (27aq). Set once. Absent, the route
    /// answers the one refusal.
    pub(super) account: std::sync::OnceLock<Arc<Accounts>>,
    /// The OAuth2 connections, typed, by name: the callback route needs the
    /// concrete provider, which the registry's trait object cannot give. The
    /// **same** providers the registry holds.
    pub(super) oauth2:
        std::collections::BTreeMap<String, Arc<ordo_identity::oauth2::OAuth2Provider>>,
    /// The OIDC connections, typed, by name, for the same reason
    /// ([`oidc`](super::oidc)).
    pub(super) oidc: std::collections::BTreeMap<String, Arc<ordo_identity::oidc::OidcProvider>>,
    /// Where an outside provider's profile is kept beside the link, for
    /// `GET /auth/identities`. `None` keeps nothing, and the route answers an
    /// empty list.
    pub identity_attrs: Option<Arc<dyn crate::federation::IdentityAttrStore>>,
    /// The optional human check every `begin` asks first (E15,
    /// [`HumanCheck`]). `None` is off, the default.
    pub human: Option<HumanCheck>,
    /// Sign-in with an emailed code, typed: `begin` hands the page a binder,
    /// which the registry's trait cannot, and the mail worker composes its
    /// messages. The **same** provider the registry holds under `email`.
    pub email: Option<Arc<crate::email_code::EmailCodeProvider>>,
    /// `ORDO_AUTH_RETURN_URLS`, read by origin: where a subdomain hand-off
    /// may send the browser ([`handoff`](super::handoff)). `None` refuses every hand-off.
    pub returns: Option<Arc<ordo_identity::origin::OriginList>>,
    /// `ORDO_AUTH_HANDOFF_SECS`: how long a hand-off code lives.
    pub handoff_secs: u64,
    /// `ORDO_AUTH_LINKING` and its window: linking by claim ([`claim`](super::claim)).
    pub linking: Linking,
    /// Guest sign-in's setting (`plan-auth-federated.md` §7A). `None` makes
    /// no guest, the default.
    pub(super) guests: Option<Guests>,
    /// The tenants' own providers ([`tenant`](super::tenant)). Set once. Absent, a `begin`
    /// that names a tenant is refused naming the setting.
    pub(super) tenant_connections:
        std::sync::OnceLock<Arc<crate::tenant_providers::TenantConnections>>,
    /// The consent ceremony's agent side ([`delegate`](super::delegate)). Set once. Absent,
    /// the two routes answer `auth_unconfigured`.
    pub(super) consent: std::sync::OnceLock<Arc<crate::consent::Ceremony>>,
    /// A person's verified email address ([`contact`](super::contact)). Set once. Absent,
    /// the routes answer `auth_unconfigured` and nobody is required to have
    /// one.
    pub(super) contact: std::sync::OnceLock<Arc<crate::contact_email::ContactEmails>>,
    /// Console keys (`plan-console.md` 8.2, G14). Set once. Absent, the
    /// `console` method is refused like any method this deployment lacks.
    pub(super) console_keys: std::sync::OnceLock<Arc<crate::console_keys::ConsoleKeys>>,
}

impl AuthState {
    /// The directory, locked **without stopping the runtime** (reported fix
    /// slow-passkey-signup, 2026-10-21).
    ///
    /// A Postgres directory runs each statement on its store's thread and
    /// waits for the answer while this lock is held. A runtime worker that
    /// blocked on a plain `lock()` behind it kept its share of the runtime,
    /// and the task that would have carried that answer could sit in that
    /// share. The holder then waited on the waiter: every sign-in and every
    /// request stopped, seen in a local end-to-end run under load. Waiting
    /// through [`ordo_exec::bridge::in_place`] hands the worker's share to
    /// another thread first. On a thread outside the runtime it is a plain
    /// lock.
    pub fn lock_directory(&self) -> std::sync::MutexGuard<'_, Directory> {
        ordo_exec::bridge::in_place(|| self.directory.lock().expect("directory mutex poisoned"))
    }

    pub fn new(registry: ProviderRegistry, directory: Directory, token_key: TokenKey) -> AuthState {
        AuthState {
            registry,
            directory: Mutex::new(directory),
            revocations: None,
            token_key,
            // An hour, and short on purpose: presence and membership are
            // re-read at every check, but a token's own claims are frozen
            // at mint, so its lifetime is how long a stale claim can live.
            // `refresh` is what makes a short token survivable.
            session_secs: ordo_identity::session::DEFAULT_SESSION_SECS,
            session_max_secs: ordo_identity::session::DEFAULT_SESSION_MAX_SECS,
            remember: None,
            policy: None,
            guess: Arc::new(crate::guess_limits::GuessLimits::in_memory(
                crate::guess_limits::Deployment::default(),
            )),
            methods_max_age: DEFAULT_METHODS_MAX_AGE,
            now: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            }),
            recorder: None,
            ceremonies: None,
            passkey: None,
            session_store: None,
            enrolment: std::sync::OnceLock::new(),
            recovery: std::sync::OnceLock::new(),
            signup: std::sync::OnceLock::new(),
            spaces: std::sync::OnceLock::new(),
            sharing: std::sync::OnceLock::new(),
            links: std::sync::OnceLock::new(),
            second_factors: std::sync::OnceLock::new(),
            account: std::sync::OnceLock::new(),
            oauth2: std::collections::BTreeMap::new(),
            oidc: std::collections::BTreeMap::new(),
            identity_attrs: None,
            human: None,
            email: None,
            returns: None,
            handoff_secs: DEFAULT_HANDOFF_SECS,
            linking: Linking::default(),
            guests: None,
            tenant_connections: std::sync::OnceLock::new(),
            consent: std::sync::OnceLock::new(),
            contact: std::sync::OnceLock::new(),
            console_keys: std::sync::OnceLock::new(),
        }
    }

    /// Give the routes a person's email address. Once.
    pub fn wire_contact(&self, contact: Arc<crate::contact_email::ContactEmails>) {
        let _ = self.contact.set(contact);
    }

    pub fn contact(&self) -> Option<&Arc<crate::contact_email::ContactEmails>> {
        self.contact.get()
    }

    /// Give the `console` method its keys. Once.
    pub fn wire_console_keys(&self, keys: Arc<crate::console_keys::ConsoleKeys>) {
        let _ = self.console_keys.set(keys);
    }

    pub fn console_keys(&self) -> Option<&Arc<crate::console_keys::ConsoleKeys>> {
        self.console_keys.get()
    }

    /// How long a console key session lasts, when console keys are wired.
    pub(super) fn console_session_secs(&self) -> u64 {
        self.console_keys()
            .map(|k| k.session_secs)
            .unwrap_or(crate::console_keys::DEFAULT_SESSION_SECS)
    }

    /// Give the delegation routes the ceremony. Once.
    pub fn wire_consent(&self, consent: Arc<crate::consent::Ceremony>) {
        let _ = self.consent.set(consent);
    }

    pub fn consent(&self) -> Option<&Arc<crate::consent::Ceremony>> {
        self.consent.get()
    }

    /// Give the hand-off its return list and its code lifetime
    /// (`plan-subdomain-signin.md`).
    pub fn with_handoff(
        mut self,
        returns: Option<ordo_identity::origin::OriginList>,
        secs: u64,
    ) -> AuthState {
        self.returns = returns.map(Arc::new);
        self.handoff_secs = secs;
        self
    }

    /// Set linking by claim: on or off, and its window ([`Linking`]).
    pub fn with_linking(mut self, linking: Linking) -> AuthState {
        self.linking = linking;
        self
    }

    /// Give `/auth/complete` the guest setting ([`guest`](super::guest)).
    pub fn with_guests(mut self, guests: Guests) -> AuthState {
        self.guests = Some(guests);
        self
    }

    pub fn guests(&self) -> Option<&Guests> {
        self.guests.as_ref()
    }

    /// Give `begin` the emailed-code provider. The same provider must be in
    /// the registry under [`crate::email_code::METHOD`].
    pub fn with_email(mut self, provider: Arc<crate::email_code::EmailCodeProvider>) -> AuthState {
        self.email = Some(provider);
        self
    }

    /// Turn the human check on.
    pub fn with_human_check(mut self, check: HumanCheck) -> AuthState {
        self.human = Some(check);
        self
    }

    /// Give the callback route a connection. The same provider must be in
    /// the registry under the same name, or `begin` cannot reach it.
    pub fn with_oauth2(
        mut self,
        provider: Arc<ordo_identity::oauth2::OAuth2Provider>,
    ) -> AuthState {
        self.oauth2.insert(provider.name().to_string(), provider);
        self
    }

    /// The connection named `name`, typed.
    pub fn oauth2(&self, name: &str) -> Option<Arc<ordo_identity::oauth2::OAuth2Provider>> {
        self.oauth2.get(name).cloned()
    }

    /// Keep outside providers' profiles in `store`.
    pub fn with_identity_attrs(
        mut self,
        store: Arc<dyn crate::federation::IdentityAttrStore>,
    ) -> AuthState {
        self.identity_attrs = Some(store);
        self
    }

    /// Give the routes the second step. Once, like [`AuthState::wire_recovery`].
    pub fn wire_second_factors(&self, second: Arc<crate::second_factors::SecondFactors>) {
        let _ = self.second_factors.set(second);
    }

    pub fn second_factors(&self) -> Option<&Arc<crate::second_factors::SecondFactors>> {
        self.second_factors.get()
    }

    /// Give the routes credential recovery. Once, like
    /// [`AuthState::wire_enrolment`]. Absent, the recovery routes answer the
    /// one refusal and sign-in is as it was.
    pub fn wire_recovery(&self, recovery: Arc<crate::recovery::Recovery>) {
        let _ = self.recovery.set(recovery);
    }

    pub fn recovery(&self) -> Option<&Arc<crate::recovery::Recovery>> {
        self.recovery.get()
    }

    /// Give the routes built-in provisioning. Once, like the others.
    pub fn wire_signup(&self, signup: Arc<crate::self_serve::Signup>) {
        let _ = self.signup.set(signup);
    }

    pub fn signup(&self) -> Option<&Arc<crate::self_serve::Signup>> {
        self.signup.get()
    }

    /// Give `POST /auth/account/delete` its state. Once.
    pub fn wire_account(&self, accounts: Arc<Accounts>) {
        let _ = self.account.set(accounts);
    }

    pub fn account(&self) -> Option<&Arc<Accounts>> {
        self.account.get()
    }

    /// Give `GET /auth/spaces` its source. Once.
    pub fn wire_spaces(&self, lister: Arc<TenantLister>) {
        let _ = self.spaces.set(lister);
    }

    pub fn spaces(&self) -> Option<&Arc<TenantLister>> {
        self.spaces.get()
    }

    /// Give the share routes their state. Once.
    pub fn wire_sharing(&self, sharing: Arc<crate::share_ops::ShareOps>) {
        let _ = self.sharing.set(sharing);
    }

    pub fn sharing(&self) -> Option<&Arc<crate::share_ops::ShareOps>> {
        self.sharing.get()
    }

    /// Give `POST /auth/link` its state. Once.
    pub fn wire_links(&self, links: Arc<crate::share_links::ShareLinks>) {
        let _ = self.links.set(links);
    }

    pub fn links(&self) -> Option<&Arc<crate::share_links::ShareLinks>> {
        self.links.get()
    }

    /// The browser's timeout for a passkey ceremony, in milliseconds.
    pub fn passkey_timeout_ms(&self) -> u64 {
        timeout_ms(
            self.passkey
                .as_ref()
                .map(|p| p.challenge_ttl_secs())
                .unwrap_or(ordo_identity::CHALLENGE_TTL_SECS),
        )
    }

    /// Give the routes what enrolment adds. Once: a second call is ignored,
    /// because the routes may already be serving with the first.
    pub fn wire_enrolment(&self, enrolment: Enrolment) {
        let _ = self.enrolment.set(enrolment);
    }

    /// Give the state the concrete deny list, for the refresh worker.
    pub fn with_session_store(
        mut self,
        store: Arc<crate::sessions::PgSessionRevocations>,
    ) -> AuthState {
        self.session_store = Some(store);
        self
    }

    /// The builder form of [`AuthState::wire_enrolment`].
    pub fn with_enrolment(self, enrolment: Enrolment) -> AuthState {
        self.wire_enrolment(enrolment);
        self
    }

    pub(super) fn enrolment(&self) -> Option<&Enrolment> {
        self.enrolment.get()
    }

    /// Give the state the typed passkey provider.
    pub fn with_passkey(mut self, passkey: Arc<ordo_identity::PasskeyProvider>) -> AuthState {
        self.passkey = Some(passkey);
        self
    }

    /// Give the state the ceremony store, for the sweep.
    pub fn with_ceremonies(
        mut self,
        ceremonies: Arc<dyn ordo_identity::CeremonyStore>,
    ) -> AuthState {
        self.ceremonies = Some(ceremonies);
        self
    }

    /// Give the routes the recorder. The **same** `Arc` the door holds, so
    /// a refusal here and a denial there land in one stream.
    pub fn with_recorder(mut self, recorder: Arc<ordo_secevent::Recorder>) -> AuthState {
        self.recorder = Some(recorder);
        self
    }

    /// Record one event. Never blocks on I/O and never fails a request.
    /// `principal` is the verified principal the event is about, or `None`
    /// for a caller who proved nothing.
    pub(super) fn record(
        &self,
        principal: Option<&ordo_identity::PrincipalId>,
        op: &str,
        kind: ordo_secevent::EventKind,
        at: Timestamp,
    ) {
        let Some(recorder) = &self.recorder else {
            return;
        };
        recorder.observe(
            ordo_secevent::Observation {
                space: None,
                subject: match principal {
                    Some(p) => ordo_secevent::Subject::member(&p.0),
                    None => ordo_secevent::Subject::Unverified,
                },
                op: op.to_string(),
                kind,
                at: ordo_commandlog::Timestamp(at.0),
                correlation: ordo_secevent::correlation::mint(),
            },
            ordo_secevent::Relationship::None,
        );
    }

    /// A try the guessing slowdown refused ([`crate::guess_limits`]): a
    /// denial, so a burst of them collapses into one entry with its count.
    pub(crate) fn record_throttled(&self, op: &str, at: Timestamp) {
        self.record(
            None,
            op,
            ordo_secevent::EventKind::denied(ordo_secevent::RecordedDecision::Throttled),
            at,
        );
    }

    /// One refusal, with the reason the caller is not told.
    pub(super) fn record_refusal(&self, op: &str, reason: &str, at: Timestamp) {
        self.refusal(None, op, reason, at);
    }

    /// One refusal after the session token verified: it names the person,
    /// so an alert can fire on one person's session failing its touch
    /// (security audit 2026-11-05, M5).
    pub(super) fn record_refusal_of(
        &self,
        principal: &ordo_identity::PrincipalId,
        op: &str,
        reason: &str,
        at: Timestamp,
    ) {
        self.refusal(Some(principal), op, reason, at);
    }

    pub(super) fn refusal(
        &self,
        principal: Option<&ordo_identity::PrincipalId>,
        op: &str,
        reason: &str,
        at: Timestamp,
    ) {
        self.record(
            principal,
            op,
            ordo_secevent::EventKind::AuthenticationFailed {
                reason: reason.to_string(),
            },
            at,
        );
    }

    /// Give the routes the deny list. The **same** `Arc` the door holds.
    pub fn with_revocations(
        mut self,
        revocations: Arc<dyn ordo_identity::session::SessionRevocations>,
    ) -> AuthState {
        self.revocations = Some(revocations);
        self
    }

    /// Give the routes renewals: the store and the deployment's setting.
    /// The deny list handed to [`AuthState::with_revocations`] should be a
    /// [`crate::renewal::RenewingRevocations`] over the same store, or a
    /// sign-out would leave the cookie live.
    pub fn with_remember(mut self, remember: crate::renewal::Remember) -> AuthState {
        self.remember = Some(Arc::new(remember));
        self
    }

    /// Give the routes the session policy layers.
    pub fn with_policy(mut self, policy: Arc<crate::session_policy::SessionPolicies>) -> AuthState {
        self.policy = Some(policy);
        self
    }

    /// Give the routes the password slowdown's layers and its shared count.
    pub fn with_guess_limits(mut self, guess: Arc<crate::guess_limits::GuessLimits>) -> AuthState {
        self.guess = guess;
        self
    }

    /// The values in force for a session for `space`: the tenant's, else
    /// the app developer's, else the deployment's ([`crate::session_policy`]).
    /// With no policy wired, the deployment's values on this state.
    pub(crate) async fn effective(&self, space: Option<&str>) -> crate::session_policy::Effective {
        match &self.policy {
            Some(p) => p.effective(space).await,
            None => {
                let (remember, remember_secs) = match &self.remember {
                    Some(r) => (r.config.on, r.config.idle_secs),
                    None => (false, crate::renewal::DEFAULT_SECS),
                };
                let d = crate::session_policy::Source::Deployment;
                crate::session_policy::Effective {
                    token_secs: self.session_secs.min(self.session_max_secs),
                    max_secs: self.session_max_secs,
                    remember,
                    remember_secs,
                    remember_max_secs: None,
                    sources: [d; 5],
                }
            }
        }
    }

    /// The last step of every sign-in, once the tenant it is for is known.
    ///
    /// 1. The session's lifetimes are the ones in force for that tenant: when
    ///    they differ from the deployment's, the token is minted again with
    ///    them and `answer` carries the new token and times.
    /// 2. The tenant is noted beside the session, so a refresh resolves the
    ///    same tenant's values.
    /// 3. A renewal family is started, and the `Set-Cookie` value given
    ///    back ([`crate::renewal`]). `None` when renewals are off for this
    ///    tenant, when the page asked not to be remembered
    ///    (`"remember": false`), or when the store could not be written: the
    ///    sign-in still stands, and the person is simply not remembered here.
    pub(crate) async fn finish_sign_in(
        &self,
        headers: &axum::http::HeaderMap,
        body: Option<&Value>,
        spec: &ordo_identity::TokenSpec,
        space: Option<String>,
        answer: &mut Value,
        now: Timestamp,
    ) -> Option<String> {
        let session = spec.session.as_ref()?;
        let principal = &spec.principal;
        let eff = self.effective(space.as_deref()).await;
        // The ceiling, or the overall limit when that is shorter.
        let ceiling = session.started_at.0.saturating_add(eff.ceiling_secs());
        if eff.token_secs != self.session_secs || eff.ceiling_secs() != self.session_max_secs {
            let mut again = spec.clone();
            // Never past the ceiling in force.
            let expires = now.0.saturating_add(eff.token_secs).min(ceiling);
            again.expires = Timestamp(expires);
            answer["token"] = json!(token::mint(&self.token_key, &again));
            answer["expires_at"] = json!(expires);
            answer["session_expires_at"] = json!(ceiling);
        }
        if let (Some(policy), Some(space)) = (&self.policy, space.as_deref()) {
            policy.note_session(&session.id.0, space, ceiling).await;
        }
        let remember = self.remember.clone()?;
        if !eff.remember {
            return None;
        }
        if body
            .and_then(|b| b.get("remember"))
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            return None;
        }
        let family = crate::renewal::Family {
            family: session.id.0.clone(),
            principal: principal.0.clone(),
            via: session.via.clone(),
            second_step: session.second_step.map(|k| k.as_str().to_string()),
            space,
            signed_in_at: now.0,
        };
        let secret = crate::renewal::mint_secret();
        let hash = crate::renewal::hash_of(&secret);
        // Never past the overall limit (owner, 2026-10-22).
        let idle = eff
            .remember_max_secs
            .map_or(eff.remember_secs, |m| m.min(eff.remember_secs));
        let until = now.0.saturating_add(idle);
        let store = remember.store.clone();
        let done = tokio::task::spawn_blocking(move || store.issue(&family, &hash, until)).await;
        match done {
            Ok(Ok(())) => Some(crate::renewal::set_cookie(headers, &secret, idle)),
            _ => {
                self.record_refusal("auth.remember", "renewal-store-unavailable", now);
                None
            }
        }
    }

    /// Set the session lifetime and the ceiling a refresh cannot pass.
    pub fn with_session_lifetime(mut self, secs: u64, max_secs: u64) -> AuthState {
        self.session_secs = secs;
        self.session_max_secs = max_secs;
        self
    }
}

/// Shared so a deployment can hand the same `Arc` to the router.
pub type SharedAuth = Arc<AuthState>;

/// The tenants' own providers ([`super::tenant`]).
impl AuthState {
    /// Give the routes the tenants' connections. Once.
    pub fn wire_tenant_connections(&self, tc: Arc<TenantConnections>) {
        let _ = self.tenant_connections.set(tc);
    }

    pub fn tenant_connections(&self) -> Option<&Arc<TenantConnections>> {
        self.tenant_connections.get()
    }

    /// The connections, when the app developer switched them on.
    pub(super) fn tenant_providers_on(&self) -> Option<Arc<TenantConnections>> {
        self.tenant_connections().filter(|t| t.enabled).cloned()
    }
}

/// The typed OIDC connections ([`super::oidc`]).
impl AuthState {
    /// Give the callback route an OIDC connection. The same provider must be
    /// in the registry under the same name, or `begin` cannot reach it.
    pub fn with_oidc(mut self, provider: Arc<OidcProvider>) -> AuthState {
        self.oidc.insert(provider.name().to_string(), provider);
        self
    }

    /// The OIDC connection named `name`, typed.
    pub fn oidc(&self, name: &str) -> Option<Arc<OidcProvider>> {
        self.oidc.get(name).cloned()
    }
}

/// The human check ([`super::human`]).
impl AuthState {
    /// The human check, for any `begin`. With the check off this is `Ok` and
    /// does nothing. With it on, the body's `human` string must verify, or
    /// the sign-in's one refusal is returned and the reason is recorded.
    ///
    /// Call it before the route does any other work.
    pub async fn check_human(&self, body: &Value, now: Timestamp) -> Result<(), Box<Response>> {
        self.check_human_for("auth.begin", body, now).await
    }

    /// [`AuthState::check_human`] for a route that is not a `begin`: the
    /// refusal is recorded under `op`.
    pub async fn check_human_for(
        &self,
        op: &str,
        body: &Value,
        now: Timestamp,
    ) -> Result<(), Box<Response>> {
        let Some(check) = &self.human else {
            return Ok(());
        };
        match check
            .verify(body.get("human").and_then(Value::as_str))
            .await
        {
            Ok(()) => Ok(()),
            Err(why) => {
                self.record_refusal(op, why.reason(), now);
                Err(Box::new(refused()))
            }
        }
    }
}
