//! `IdentityAccess`: the door over verified claims, the access engine every
//! request is checked against.

use std::sync::Arc;

use ordo_api::{AccessChecker, AccessDecision};

use crate::{clones, deploy, deployment_access, identity_keys, metrics, peer_door, second_factors};

// ── real credentials: the door over verified claims ──────────────────────

/// The door, answered properly: a signed bearer token is verified into
/// [`TokenClaims`], and `AccessEngine` decides. Replaces `MemberAccess`,
/// whose `member:<id>` form asserted a principal rather than proving one.
///
/// Two properties the wire depends on:
///
/// - **One answer.** Every refusal — bad signature, expired token,
///   no membership, suspended, op not in role, capability outside its
///   allowlist or space, stale step-up — is the same `Deny`. The
///   *reasons* are rich and they go to the operator's audit path; a caller
///   who could tell them apart could enumerate memberships and op names by
///   watching which complaint changes.
/// - **The clock is an input.** `now` comes from the checker, not from the
///   token, so an expiry cannot be outrun by a caller lying about the
///   time, and a suspension takes effect on the next request rather than
///   at the next expiry.
pub struct IdentityAccess {
    /// The access state, **shared**. An `Arc` rather than an owned engine
    /// because `ordo_host::platform_ops::PlatformOps` reads the same state
    /// to answer `std.space.callersOf` (8r), and an audit surface computed
    /// from a second copy would answer about a deployment that is not the
    /// one serving. One engine, one answer, one place a membership change
    /// lands.
    pub engine: Arc<ordo_identity::AccessEngine>,
    pub key: ordo_identity::TokenKey,
    /// Wall clock, injectable so conformance can pin it.
    pub now: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Where denials go with their reasons. The wire never sees these.
    ///
    /// This **replaces** the old `Mutex<Vec<String>>` audit buffer, which
    /// was a test-observation device rather than a record: it was drained by
    /// whoever asked first, it lived only in this process, and nothing could
    /// check that it had not been edited. What goes in now is the routed,
    /// collapsible input to the hash-chained security-event stream (7a,
    /// `security-logging-design.md` §6.1). [`IdentityAccess::take_audit`]
    /// still renders the same prose out of it, so an operator reading a
    /// denial sees what they saw before — the difference is that the prose
    /// is now a *rendering of* a record instead of the only trace.
    ///
    /// Nothing here does I/O. §6.1 pins that stream appends run off the
    /// request path: a denial must never delay a legitimate write, and a
    /// failed append is an operational alert rather than a failed request.
    /// A deployment drains this recorder from the job queue into a
    /// `SecurityStore`; with no drainer wired, entries accumulate in memory
    /// and `take_audit` is the drain.
    pub stream: Arc<ordo_secevent::Recorder>,
    /// The counter substrate. Every denial increments
    /// `ordo_denials_total{space,principal,principal_kind,op}` here, which
    /// is the mandatory deny-volume-per-principal-per-space alert's only
    /// input (`implementation.md` §Observability, checklist 7b).
    ///
    /// The door is the right place for it and the audit trail is not: the
    /// audit vector is drained by whoever asks and is unaggregated prose,
    /// while an alert needs a monotone count per series. They record the
    /// same events for different readers.
    pub metrics: Arc<metrics::Metrics>,
    /// Where the door asks whether a claimed delegation has been withdrawn
    /// — the one authorization question a bearer string cannot answer.
    ///
    /// `None` is a deployment that records no delegations, and it is not a
    /// hole: [`IdentityAccess::token_gate`] then refuses **every** token
    /// that claims one, because a delegation nothing can confirm is a
    /// delegation nobody can revoke. Failing closed on exactly the calls
    /// whose authority cannot be checked, and on nothing else, is what keeps
    /// DL §8's word "revocable" true — see `ordo_identity::delegation` for
    /// the argument, including why this registry sits in the request path
    /// when the grant registry deliberately does not.
    pub delegations: Option<Arc<dyn ordo_identity::delegation::DelegationRegistry>>,
    /// Where the door asks whether a session has been logged out: the
    /// second authorization question a bearer string cannot answer, and the
    /// one that runs on **every** request.
    ///
    /// # What it costs per request
    ///
    /// One `RwLock` read acquisition and one `BTreeSet` lookup over the
    /// revoked session ids: a handful of comparisons of a 32-character
    /// string, no allocation, no syscall, **no I/O**. It runs after
    /// `ordo_identity::verify` has already computed an HMAC-SHA256 over the
    /// payload, and it is not measurable beside that. Contrast the
    /// delegation registry above, which *is* a database round trip and is
    /// paid only by the calls that claim a delegation.
    ///
    /// That cost is what `ordo_host::sessions::PgSessionRevocations` is
    /// shaped around: the list lives in memory, is loaded when the store is
    /// built, is written through on logout and is re-read on a cadence. The
    /// door never queries.
    ///
    /// # `None`, and why it is not a hole
    ///
    /// A deployment with no revocation store cannot have revoked anything,
    /// because [`crate::auth::logout`] is served from the same store and
    /// answers `auth_unconfigured` without one. So `None` is "no logout
    /// exists here", which is exactly what the old behaviour was, rather
    /// than "logouts happen and are ignored". This differs from the
    /// delegation registry on purpose: a delegation can be recorded by
    /// another process and a missing registry means unconfirmable, while a
    /// revocation can only arrive through this same deployment's own route.
    ///
    /// # Only a session is checked
    ///
    /// A token with no `SessionClaim` is not a session: a capability token
    /// and a delegated token are each ended by withdrawing the grant or the
    /// consent they were minted against, which the registry above and the
    /// grant registry already answer. Nothing is skipped by this.
    pub revocations: Option<Arc<dyn ordo_identity::session::SessionRevocations>>,
    /// Where the door asks whether a **share** grant (`shr_`) is still live
    /// (`plan-sharing.md` §3.5, G5). The person who revokes a share is not the
    /// holder of the window token and gets no say in its life, so, on
    /// delegation's argument, the registry is consulted for these grants on
    /// every call that presents one and for no other grant. `None` refuses
    /// every `shr_` token: a share nothing can confirm is a share nobody can
    /// revoke. An unreachable registry refuses them too, and refuses nothing
    /// else. Ordinary capability grants keep the rule that the registry is
    /// never consulted to admit a request.
    pub shares: Option<Arc<dyn ordo_identity::grants::GrantRegistry>>,
    /// Where the door reads stored program versions to learn the renames
    /// between the version a token was minted under and the one serving
    /// its tenant (`crate::grant_names::load_map`), when this node has not
    /// read them yet: after a restart, or on a replica that never served
    /// the old version. `None` restates only what the node served.
    pub names: Option<ordo_exec::Pool>,
    /// What each tenant requires of a session's second step, and what the
    /// deployment does (`plan-second-factor.md` §5.4). Set once, from the
    /// object the sign-in gate and the admission op share, so a level an owner
    /// sets is the level the next request meets. Empty, the door asks nothing
    /// of a session's second step, which is every deployment without one
    /// configured.
    pub second_step: std::sync::OnceLock<Arc<second_factors::SecondStepLevels>>,
    /// The deployment's own space, the one space a deployment token's
    /// platform ops answer in (`deployment_access::decide`). Unset, a
    /// deployment token reaches none.
    pub console_home: std::sync::OnceLock<String>,
    /// The identity service's keys (`plan-identity-service.md` 4.2): what a
    /// deployment token, 3 segments, is verified with. Unset, the door
    /// accepts no deployment token, and records each one it refuses.
    pub deployment: std::sync::OnceLock<Arc<identity_keys::IdentityKeys>>,
    /// Which tenants are staging clones, and who opens them
    /// (`plan-versions.md` §3.4, owner ruling 2026-11-23, Q12). Unset, no
    /// person's deployment token reaches an app op anywhere.
    pub clones: std::sync::OnceLock<Arc<clones::CloneAccess>>,
    /// The door for other Ordo deployments (`plan-federation-grants.md`,
    /// step G3): what a token from the identity service for a grantee is
    /// checked with. Unset, every such token gets the uniform denial.
    pub peer: std::sync::OnceLock<Arc<peer_door::PeerDoor>>,
    /// Whether a space still has key custody (PR 59 finding). A space the
    /// engine still allows and custody no longer holds was deleted, here
    /// or on another replica, and this door has not been rebuilt since. It
    /// gets the uniform denial a space that never existed gets, at once,
    /// rather than the executor's `internal` until the next access refresh.
    /// Unset, the door does not ask.
    pub custody: std::sync::OnceLock<Arc<CustodyProbe>>,
}

/// Does this space still have key custody? Asked only for a space the
/// engine has allowed, so a caller cannot make it look up spaces at will.
pub type CustodyProbe = dyn Fn(&str) -> bool + Send + Sync;

/// Whether `space` was erased: custody answers that it holds no keys for
/// it. Only "no such space" counts. A store that did not answer is not a
/// deletion, and is left to the caller's own refusal. The one reading of
/// it, for the door ([`custody_probe`]) and the routines alike.
pub fn custody_gone(keys: &dyn ordo_crypto::KeyProvider, space: &str) -> bool {
    matches!(
        keys.current_epoch(&ordo_crypto::SpaceId(space.to_string())),
        Err(ordo_crypto::KeyError::UnknownSpace)
    )
}

/// The door's [`CustodyProbe`] over the deployment's key custody.
pub fn custody_probe(deployment: Arc<deploy::Deployment>) -> Arc<CustodyProbe> {
    Arc::new(move |space: &str| !custody_gone(deployment.current().exec.keys.as_ref(), space))
}

impl IdentityAccess {
    /// Give the door its door for other deployments. Once.
    pub fn wire_peer(&self, peer: Arc<peer_door::PeerDoor>) {
        let _ = self.peer.set(peer);
    }

    /// The same, for a door being built.
    pub fn with_peer(self, peer: Arc<peer_door::PeerDoor>) -> IdentityAccess {
        self.wire_peer(peer);
        self
    }

    /// Tell the door which tenants are clones. Once.
    pub fn wire_clones(&self, access: Arc<clones::CloneAccess>) {
        let _ = self.clones.set(access);
    }

    /// The same, for a door being built.
    pub fn with_clones(self, access: Arc<clones::CloneAccess>) -> IdentityAccess {
        self.wire_clones(access);
        self
    }

    /// The cloned member a person's deployment token opens `space` as, for
    /// an app op: `Some` only in a clone, for a staging admin or a person
    /// `clone.readers` names.
    fn clone_member(
        &self,
        claims: &ordo_identity::deployment_token::DeploymentClaims,
        space: &str,
        op: &str,
    ) -> Option<String> {
        if deployment_access::is_platform_op(op) {
            return None;
        }
        let admin = claims.role == ordo_identity::deployment_token::ROLE_ADMIN;
        self.clones.get()?.opens_as(space, &claims.sub, admin)
    }
    /// Give the door the identity service's keys. Once.
    pub fn wire_identity_keys(&self, keys: Arc<identity_keys::IdentityKeys>) {
        let _ = self.deployment.set(keys);
    }

    /// The same, for a door being built.
    pub fn with_identity_keys(self, keys: Arc<identity_keys::IdentityKeys>) -> IdentityAccess {
        self.wire_identity_keys(keys);
        self
    }

    /// Give the door the second-step levels it asks of a session. Once: a
    /// second call is ignored, because the door may already be serving.
    pub fn wire_second_step(&self, levels: Arc<second_factors::SecondStepLevels>) {
        let _ = self.second_step.set(levels);
    }

    /// What an allowed call still meets, for the direct door and for another
    /// deployment's call for a person alike (`plan-federation-grants.md`
    /// 5). `None` lets it through.
    ///
    /// - **A deleted space is a space that does not exist** (PR 59
    ///   finding). The engine still holds its profile until this door is
    ///   rebuilt; its keys are already gone. Recorded as the engine records
    ///   a space it has no profile for. Its owner's own `std.space.delete`
    ///   goes through: the keys go first, so a deletion that stopped halfway
    ///   left rows only the same deletion takes away.
    /// - **A space that requires a second step refuses a session that
    ///   skipped it.** A person who signed in without naming the tenant met
    ///   no requirement then, and meets it here, for every op. Recorded with
    ///   its own decision so the tenant's owner can tell "sign in again
    ///   naming us" from a permission problem.
    /// - **A call made for a person carries no session**, so it carries no
    ///   proof of a second step: `for_a_person` asks the same levels
    ///   whether the space requires one at all (owner, 2026-12-09).
    fn refused_after_allow(
        &self,
        claims: &ordo_identity::TokenClaims,
        space: &str,
        op: &str,
        for_a_person: bool,
    ) -> Option<ordo_secevent::RecordedDecision> {
        use ordo_secevent::RecordedDecision;
        let finishes = op == crate::exit_ops::DELETE && !for_a_person;
        if !finishes && self.erased(space) {
            return Some(RecordedDecision::NoProfileForSpace);
        }
        let levels = self.second_step.get()?;
        let refused = if for_a_person {
            levels.requires_of_a_call_without_a_session(space)
        } else {
            levels.refuses(claims, space)
        };
        refused.then_some(RecordedDecision::SecondStepRequired)
    }

    /// Whether `space` was deleted: the custody probe, when wired, says its
    /// keys are gone.
    fn erased(&self, space: &str) -> bool {
        self.custody.get().is_some_and(|has| !has(space))
    }

    /// Tell the door how to ask whether a space still has key custody.
    /// Once.
    pub fn wire_custody(&self, probe: Arc<CustodyProbe>) {
        let _ = self.custody.set(probe);
    }

    /// The same, for a door being built.
    pub fn with_custody(self, probe: Arc<CustodyProbe>) -> IdentityAccess {
        self.wire_custody(probe);
        self
    }

    /// Tell the door the deployment's own space. Once.
    pub fn wire_console_home(&self, home: &str) {
        let _ = self.console_home.set(home.to_string());
        // The engine's opening (ask 37) is for this space alone.
        self.engine
            .set_own_space(&ordo_identity::principal::SpaceId(home.to_string()));
    }

    /// The same, for a door being built.
    pub fn with_console_home(self, home: &str) -> IdentityAccess {
        self.wire_console_home(home);
        self
    }

    /// The ordinary constructor: a door with its own security-event
    /// recorder and its own metrics registry.
    ///
    /// Takes the engine by value and shares it. A deployment that also
    /// stands up `platform_ops::PlatformOps` wants the same `Arc` in both
    /// and should build it once — [`IdentityAccess::sharing`].
    pub fn new(
        engine: ordo_identity::AccessEngine,
        key: ordo_identity::TokenKey,
        now: Box<dyn Fn() -> u64 + Send + Sync>,
        metrics: Arc<metrics::Metrics>,
    ) -> IdentityAccess {
        IdentityAccess::sharing(Arc::new(engine), key, now, metrics)
    }

    /// The same, over an engine the caller already shares with something
    /// else — the platform ops, above all.
    pub fn sharing(
        engine: Arc<ordo_identity::AccessEngine>,
        key: ordo_identity::TokenKey,
        now: Box<dyn Fn() -> u64 + Send + Sync>,
        metrics: Arc<metrics::Metrics>,
    ) -> IdentityAccess {
        IdentityAccess {
            engine,
            key,
            now,
            stream: Arc::new(ordo_secevent::Recorder::default()),
            metrics,
            delegations: None,
            revocations: None,
            shares: None,
            names: None,
            second_step: std::sync::OnceLock::new(),
            console_home: std::sync::OnceLock::new(),
            clones: std::sync::OnceLock::new(),
            deployment: std::sync::OnceLock::new(),
            peer: std::sync::OnceLock::new(),
            custody: std::sync::OnceLock::new(),
        }
    }

    /// Give the door the database its stored versions are read from, for
    /// a token minted before a rename ([`IdentityAccess::names`]).
    pub fn with_names(mut self, control: ordo_exec::Pool) -> IdentityAccess {
        self.names = Some(control);
        self
    }

    /// The renames each of a token's pins needs, loaded into the node's
    /// maps ([`crate::grant_names::load_map`]). Nothing for a token with no
    /// grant, a tenant whose version the engine does not know, or a door
    /// with no database to read.
    async fn learn_names(
        &self,
        claims: &ordo_identity::TokenClaims,
    ) -> Result<(), ordo_fault::StoreFault> {
        let (Some(grant), Some(control)) = (claims.capability.as_ref(), self.names.as_ref()) else {
            return Ok(());
        };
        let Some(serving) = self.engine.version_of(grant.space()) else {
            return Ok(());
        };
        let pinned: std::collections::BTreeSet<&str> = grant
            .pins()
            .values()
            .filter_map(|p| p.version.as_deref())
            .filter(|v| *v != serving)
            .collect();
        for from in pinned {
            crate::grant_names::load_map(control, from, &serving).await?;
        }
        Ok(())
    }

    /// Give the door the registry it asks about share grants. Builder-shaped
    /// for the reason [`IdentityAccess::with_delegations`] gives.
    pub fn with_shares(
        mut self,
        registry: Arc<dyn ordo_identity::grants::GrantRegistry>,
    ) -> IdentityAccess {
        self.shares = Some(registry);
        self
    }

    /// Give the door a delegation registry to ask.
    ///
    /// Builder-shaped rather than a fifth constructor argument because most
    /// deployments and every existing test have no delegations at all, and
    /// a required argument would have every one of them pass `None` — which
    /// reads as a decision nobody made.
    pub fn with_delegations(
        mut self,
        registry: Arc<dyn ordo_identity::delegation::DelegationRegistry>,
    ) -> IdentityAccess {
        self.delegations = Some(registry);
        self
    }

    /// Give the door a deny list to consult. Builder-shaped for the reason
    /// [`IdentityAccess::with_delegations`] gives.
    pub fn with_revocations(
        mut self,
        revocations: Arc<dyn ordo_identity::session::SessionRevocations>,
    ) -> IdentityAccess {
        self.revocations = Some(revocations);
        self
    }

    /// Drain the recorded events as operator-facing prose — the detail
    /// behind the one wire answer.
    ///
    /// Draining closes every open collapse window and **removes** the
    /// entries, so a deployment that also runs a
    /// [`crate::secdrain::SecurityDrain`] must not call this: the two
    /// split the entries between them, and what this one takes never
    /// reaches the durable stream. It is the drain for a process with no
    /// durable stream wired, and for tests.
    pub fn take_audit(&self) -> Vec<String> {
        self.stream
            .take_rendered(ordo_commandlog::Timestamp((self.now)()))
    }

    /// The security events themselves, drained. What a
    /// `SecurityStore` append takes. Same warning as
    /// [`IdentityAccess::take_audit`]: these have left the recorder.
    pub fn take_events(&self) -> Vec<ordo_secevent::StreamEntry> {
        self.stream
            .drain_all(ordo_commandlog::Timestamp((self.now)()))
    }
}

/// What the security record names as the "op" for a token-gate refusal.
///
/// The gate runs before any op is known — that is the property that makes
/// [`ordo_api::ErrorCode::DelegationRequired`] safe to distinguish — so
/// there is no op to name. An empty string would be recorded as
/// `<unprintable>` by [`ordo_secevent::sanitize_op`], which reads as a
/// hostile name rather than as an absent one; this says which gate refused,
/// in the character set the sanitizer admits.
pub const DELEGATION_GATE_OP: &str = "delegation-gate";

/// What the record names as the "op" for a refusal by the share gate, for
/// [`DELEGATION_GATE_OP`]'s reason.
pub const SHARE_GATE_OP: &str = "share-gate";

/// What the record names as the "op" when `GET /live` refuses a token that
/// does not verify, for [`DELEGATION_GATE_OP`]'s reason: a stream is opened
/// before any op is named.
pub const LIVE_GATE_OP: &str = "live-gate";

impl IdentityAccess {
    /// Was this verified token's session logged out, or were all of the
    /// person's sessions ended (a credential reset, a recovery)? The one
    /// session-revocation check: `check` (every op) and `token_known`
    /// (`GET /live`) both ask it. No list, or a token with no session,
    /// is not revoked (see the `revocations` field).
    /// An app session's half of [`AccessChecker::presence_required`]: would
    /// `check` allow it with a touch made now, and nothing else changed?
    fn session_presence_required(&self, token: &str, space: &str, op: &str) -> bool {
        if self.closed_to_app_tokens(space, op) {
            return false;
        }
        let at = (self.now)();
        let now = ordo_identity::principal::Timestamp(at);
        let Ok(claims) = ordo_identity::verify(&self.key, token, now) else {
            return false;
        };
        if claims.capability.is_some()
            || claims.delegation.is_some()
            || claims.session.is_none()
            || self.session_ended(&claims)
        {
            return false;
        }
        let touched = ordo_identity::TokenClaims {
            user_presence_at: Some(now),
            ..claims
        };
        let ispace = ordo_identity::principal::SpaceId(space.to_string());
        matches!(
            self.engine.check(&touched, &ispace, op, now),
            ordo_identity::access::Decision::Allow
        ) && !self
            .second_step
            .get()
            .is_some_and(|levels| levels.refuses(&touched, space))
    }

    /// Is this an act on the deployment itself, in its own space? No app
    /// token makes one ([`deployment_access::deployments_own`]). A door not
    /// told its own space closes nothing by it.
    fn closed_to_app_tokens(&self, space: &str, op: &str) -> bool {
        self.console_home.get().is_some_and(|home| home == space)
            && deployment_access::deployments_own(op)
    }

    fn session_ended(&self, claims: &ordo_identity::TokenClaims) -> bool {
        match (&self.revocations, claims.session.as_ref()) {
            (Some(list), Some(session)) => {
                list.is_revoked(&session.id)
                    || list.principal_ended(&claims.principal, session.started_at)
            }
            _ => false,
        }
    }

    /// Verify a deployment token with the identity service's keys. No keys
    /// wired is a refusal, `no-keys`.
    fn deployment_claims(
        &self,
        token: &str,
        now: u64,
    ) -> Result<
        ordo_identity::deployment_token::DeploymentClaims,
        ordo_identity::deployment_token::DeploymentTokenError,
    > {
        match self.deployment.get() {
            Some(keys) => keys.verify(token, now),
            None => Err(
                ordo_identity::deployment_token::DeploymentTokenError::Unverifiable(
                    ordo_identity::jose::JoseError("no-keys"),
                ),
            ),
        }
    }

    /// The touch a person's deployment token needs for `op` in the home
    /// space: the presence gate the engine holds for it, inside the
    /// deployment's window. `None` when the op asks none.
    fn deployment_touch_window(&self, op: &str) -> Option<u64> {
        match self.engine.step_up_for(op, None) {
            ordo_identity::StepUpRequirement::None => None,
            ordo_identity::StepUpRequirement::Presence { max_age_secs } => {
                Some(max_age_secs.min(self.engine.step_up_max_age_secs()))
            }
        }
    }

    /// The realm table's answer for a verified deployment token.
    fn deployment_realm(
        &self,
        claims: &ordo_identity::deployment_token::DeploymentClaims,
        space: &str,
        op: &str,
        now: u64,
    ) -> deployment_access::Realm {
        if self.clone_member(claims, space, op).is_some() {
            return deployment_access::clone_realm(claims, now);
        }
        deployment_access::decide(
            claims,
            self.console_home.get().map(String::as_str),
            space,
            op,
            self.deployment_touch_window(op),
            now,
        )
    }

    /// The door's decision on a deployment token (`plan-identity-service.md`
    /// 4.3), recorded either way under the token's `sub`. A token that does
    /// not verify is recorded with no name and the reason.
    fn check_deployment(
        &self,
        token: &str,
        space: &str,
        op: &str,
        at: u64,
        stamp: &ordo_secevent::Stamp,
    ) -> AccessDecision {
        use deployment_access::Realm;
        use ordo_secevent::{RecordedDecision, Relationship, Subject};

        let cspace = ordo_commandlog::SpaceId(space.to_string());
        let claims = match self.deployment_claims(token, at) {
            Ok(c) => c,
            Err(e) => {
                self.stream.deny(
                    Some(&cspace),
                    Subject::Unverified,
                    op,
                    deployment_access::refused_as(&e),
                    stamp,
                    Relationship::None,
                );
                self.metrics.deny(space, "unknown", "unverified", op);
                return AccessDecision::Deny;
            }
        };
        let kind = deployment_access::metric_kind(&claims);
        let subject = deployment_access::subject(&claims);
        let refused = |decision: RecordedDecision| {
            self.stream.deny(
                Some(&cspace),
                subject.clone(),
                op,
                decision,
                stamp,
                Relationship::None,
            );
            self.metrics.deny(space, &claims.sub, kind, op);
            AccessDecision::Deny
        };
        match self.deployment_realm(&claims, space, op, at) {
            Realm::Allow => {
                self.stream.observe(
                    ordo_secevent::Observation {
                        space: Some(cspace.clone()),
                        subject: subject.clone(),
                        op: op.to_string(),
                        kind: ordo_secevent::EventKind::Authenticated,
                        at: stamp.at,
                        correlation: stamp.correlation.clone(),
                    },
                    Relationship::None,
                );
                // In a staging clone the person acts as its founding owner,
                // and is recorded beside it as the one who acted (Q12).
                match self.clone_member(&claims, space, op) {
                    Some(member) => AccessDecision::Allow {
                        principal: member,
                        agent: Some(claims.sub.clone()),
                        deployment: false,
                    },
                    None => AccessDecision::Allow {
                        principal: claims.sub.clone(),
                        agent: None,
                        deployment: deployment_access::speaks_for_owner(&claims),
                    },
                }
            }
            Realm::PresenceRequired => refused(RecordedDecision::StepUpStale),
            Realm::Deny => refused(RecordedDecision::OutsideDeploymentRealm),
        }
    }

    /// The door for other deployments' decision on `op` in `space`
    /// ([`peer_door::PeerDoor::decide`]), and what only this door knows of
    /// a tenant a grantee's call as itself was let in to (I3):
    ///
    /// - an erased space gets the answer a space that never let it in gets;
    /// - an op that asks for a reauth is refused by name, unless
    ///   [`peer_door::LET_IN_PASSES_REAUTH`]: there is no person to ask.
    ///
    /// A tenant's second sign-in step is not asked: it is its members'.
    /// Both the decision and the named refusal read this, so they agree.
    fn peer_decision(&self, token: &str, space: &str, op: &str) -> peer_door::PeerDecision {
        let Some(peer) = self.peer.get() else {
            return peer_door::PeerDecision::Unknown;
        };
        let ispace = ordo_identity::principal::SpaceId(space.to_string());
        let decided = peer.decide_call(
            token,
            space,
            op,
            self.console_home.get().map(String::as_str),
            || self.engine.reads_in(&ispace, op),
        );
        // A key is asked in the deployment's own space too, where a grantee
        // deployment's call is not: the owner's rule for a tenant's key
        // (2026-12-27), applied to every key.
        let is_key = crate::grant_keys::is_key_shape(token);
        let asks_reauth = || {
            !matches!(
                self.engine.step_up_in(&ispace, op, None),
                ordo_identity::StepUpRequirement::None
            )
        };
        if let peer_door::PeerDecision::AsItself { grantee, subject } = &decided {
            if is_key && asks_reauth() && !peer.keys_pass_reauth() {
                return peer_door::key_needs_reauth(grantee, op, subject.clone());
            }
        }
        let peer_door::PeerDecision::LetIn {
            grantee,
            from,
            subject,
        } = decided
        else {
            return decided;
        };
        if self.erased(space) {
            return peer_door::not_let_in(&grantee, op, &from, subject);
        }
        if is_key {
            if asks_reauth() && !peer.keys_pass_reauth() {
                return peer_door::key_needs_reauth(&grantee, op, subject);
            }
        } else if asks_reauth() && !peer_door::LET_IN_PASSES_REAUTH {
            return peer_door::PeerDecision::Refused {
                decision: ordo_secevent::RecordedDecision::StepUpRequired,
                subject,
                why: Some(format!(
                    "grantee `{grantee}`, op `{op}`: this deployment asks for a reauth for \
                     this op, and a call as itself carries no person to reauth. Fix: call it \
                     for a person, who reauths at this deployment; or the deployment owner \
                     lowers ORDO_SECURITY_LEVEL from high, or removes the op from \
                     ORDO_STEP_UP_REQUIRED_OPS"
                )),
            };
        }
        peer_door::PeerDecision::LetIn {
            grantee,
            from,
            subject,
        }
    }

    /// The door's decision on another deployment's call
    /// (`plan-federation-grants.md` 5, step G3). The grant decides first
    /// ([`peer_door::PeerDoor::decide`]); on behalf of a person, the access
    /// engine then decides for that person as for a direct sign-in. Every
    /// call is recorded with the person and the grantee.
    fn check_peer(
        &self,
        token: &str,
        space: &str,
        op: &str,
        at: u64,
        stamp: &ordo_secevent::Stamp,
    ) -> AccessDecision {
        use ordo_secevent::{RecordedDecision, Relationship, Subject};

        let cspace = ordo_commandlog::SpaceId(space.to_string());
        let decision = self.peer_decision(token, space, op);
        let deny = |subject: Subject, decision: RecordedDecision, who: &str| {
            self.stream.deny(
                Some(&cspace),
                subject,
                op,
                decision,
                stamp,
                Relationship::None,
            );
            self.metrics.deny(space, who, "peer", op);
            AccessDecision::Deny
        };
        let allowed = |subject: Subject| {
            self.stream.observe(
                ordo_secevent::Observation {
                    space: Some(cspace.clone()),
                    subject,
                    op: op.to_string(),
                    kind: ordo_secevent::EventKind::Authenticated,
                    at: stamp.at,
                    correlation: stamp.correlation.clone(),
                },
                Relationship::None,
            );
        };
        match decision {
            peer_door::PeerDecision::Unknown => deny(
                Subject::Unverified,
                RecordedDecision::PeerTokenRefused,
                "unknown",
            ),
            peer_door::PeerDecision::Refused {
                decision, subject, ..
            } => deny(subject, decision, "peer"),
            peer_door::PeerDecision::AsItself { grantee, subject }
            | peer_door::PeerDecision::LetIn {
                grantee, subject, ..
            } => {
                allowed(subject);
                AccessDecision::allow(peer_door::agent(&grantee))
            }
            peer_door::PeerDecision::OnBehalf {
                person,
                grantee,
                subject,
            } => {
                use ordo_identity::access::Decision;
                let claims = ordo_identity::TokenClaims {
                    principal: person.clone(),
                    capability: None,
                    client: None,
                    user_presence_at: None,
                    delegation: None,
                    session: None,
                };
                let ispace = ordo_identity::principal::SpaceId(space.to_string());
                match self
                    .engine
                    .check(&claims, &ispace, op, ordo_identity::Timestamp(at))
                {
                    Decision::Allow => {
                        if let Some(why) = self.refused_after_allow(&claims, space, op, true) {
                            return deny(subject, why, &person.0);
                        }
                        allowed(subject);
                        let member = self
                            .engine
                            .member_id_of(&ispace, &person)
                            .map(str::to_string)
                            .unwrap_or_else(|| person.0.clone());
                        AccessDecision::Allow {
                            principal: member,
                            agent: Some(peer_door::agent(&grantee)),
                            deployment: false,
                        }
                    }
                    Decision::Deny { reason, .. } => {
                        deny(subject, RecordedDecision::from(&reason), &person.0)
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl AccessChecker for IdentityAccess {
    /// The registry gate, ahead of everything the op or the space decides.
    ///
    /// Three things it deliberately does not do:
    ///
    /// - **It does not verify the token's signature to decide the answer.**
    ///   It does verify it, because an unverifiable token has claimed
    ///   nothing and must fall through to the ordinary door (which will
    ///   refuse it as `access_denied`, the same as every other bad token —
    ///   answering `delegation_required` for a forged string would let a
    ///   stranger tell a signed token from an unsigned one).
    /// - **It does not look at the space.** The delegation names its own,
    ///   and a mismatch between that and the request's is
    ///   `DelegationSpaceMismatch` at the door, under the uniform answer —
    ///   because *that* one does depend on what the caller sent.
    /// - **It does not record a metric per token.** A denial here is
    ///   recorded in the security stream against the principal, which is
    ///   proven; a series keyed on the delegation id would let a caller
    ///   mint unbounded series by guessing.
    async fn token_gate(&self, token: &str, op: &str) -> ordo_api::TokenGate {
        use ordo_secevent::{RecordedDecision, Subject};

        // An API key is proved in memory, so the gate waits for nothing.
        // Another deployment's token: verified, its chain checked and its
        // person resolved here, where the door may wait (`peer_door`),
        // knowing the op, so a person new here is signed up only for an op
        // the grant covers. `check` then decides each op in memory.
        if peer_door::decides(token) {
            return match self.peer.get() {
                Some(p) => p.admit(token, Some(op).filter(|o| !o.is_empty())).await,
                None => ordo_api::TokenGate::Pass,
            };
        }
        // A deployment token: fetch the identity service's keys once if it
        // names one the door does not hold, then let `check` decide. It
        // claims no delegation and no share.
        if ordo_identity::deployment_token::is_deployment_shape(token) {
            if let Some(keys) = self.deployment.get() {
                keys.prepare(token).await;
            }
            return ordo_api::TokenGate::Pass;
        }
        let at = (self.now)();
        let now = ordo_identity::Timestamp(at);
        let Ok(claims) = ordo_identity::verify(&self.key, token, now) else {
            return ordo_api::TokenGate::Pass;
        };
        // A grant made before a rename: the renames between its version and
        // the serving one, read from the stored versions when this node has
        // not read them, so `check` reads the token in today's names on
        // every replica and after a restart. A version no longer stored is
        // refused at `check` as `versions_disagree`.
        if let Err(e) = self.learn_names(&claims).await {
            if e.is_busy() {
                return ordo_api::TokenGate::Busy;
            }
            eprintln!("door: the renames a token needs were not read ({e})");
        }
        // A share grant is asked about first, whatever else the token claims.
        if let Some(grant) = claims
            .capability
            .as_ref()
            .filter(|g| g.id().0.starts_with(crate::share_ops::GRANT_PREFIX))
        {
            let live = match &self.shares {
                Some(reg) => match reg.is_live(grant.space(), grant.id(), now).await {
                    Ok(live) => live,
                    // Unread is not "not live": the door cannot say, so the
                    // caller is told to retry (reported fix
                    // pool-exhaustion-reads-as-denied).
                    Err(_) => return ordo_api::TokenGate::Busy,
                },
                None => false,
            };
            if !live {
                let stamp = ordo_secevent::Stamp::new(
                    ordo_commandlog::Timestamp(at),
                    ordo_secevent::correlation::mint(),
                );
                let cspace = ordo_commandlog::SpaceId(grant.space().0.clone());
                self.stream.deny(
                    Some(&cspace),
                    Subject::capability(&claims.principal.0),
                    SHARE_GATE_OP,
                    RecordedDecision::ShareNotLive,
                    &stamp,
                    ordo_secevent::relationship(&self.engine, &claims, &cspace),
                );
                self.metrics.deny(
                    &grant.space().0,
                    &claims.principal.0,
                    "shared",
                    SHARE_GATE_OP,
                );
                return ordo_api::TokenGate::ShareNotLive;
            }
        }
        let Some(d) = claims.delegation.clone() else {
            // §8: without a delegation an agent "acts only as itself".
            // Not a refusal — an ordinary call.
            return ordo_api::TokenGate::Pass;
        };
        // A deployment with no registry cannot confirm any delegation, so it
        // confirms none. See the field's doc for why that is the honest
        // reading rather than a hole.
        let live = match &self.delegations {
            // An unreachable registry admits nothing and denies nothing: the
            // caller is told to retry (reported fix
            // pool-exhaustion-reads-as-denied).
            Some(reg) => match reg.is_live(&d.space, &d.id, now).await {
                Ok(live) => live,
                Err(_) => return ordo_api::TokenGate::Busy,
            },
            None => false,
        };
        if live {
            return ordo_api::TokenGate::Pass;
        }
        let stamp = ordo_secevent::Stamp::new(
            ordo_commandlog::Timestamp(at),
            ordo_secevent::correlation::mint(),
        );
        let cspace = ordo_commandlog::SpaceId(d.space.0.clone());
        // The op is unknown here by construction — that is the property that
        // makes this class safe to distinguish — so the record names the
        // gate rather than inventing an op the caller never got to.
        self.stream.deny(
            Some(&cspace),
            Subject::capability(&claims.principal.0),
            DELEGATION_GATE_OP,
            RecordedDecision::DelegationNotLive,
            &stamp,
            ordo_secevent::relationship(&self.engine, &claims, &cspace),
        );
        self.metrics.deny(
            &d.space.0,
            &claims.principal.0,
            "delegated",
            DELEGATION_GATE_OP,
        );
        ordo_api::TokenGate::DelegationNotLive
    }

    /// Whether the token verifies under this deployment's key, for the one
    /// place the door holds a connection before it can run [`Self::check`]
    /// (`GET /live`). Records the refusal as `check` would for an
    /// unverifiable token, under the gate's own name: there is no op yet.
    /// The deployment's own space: where a visitor's call to a public op
    /// runs (`design-public-path.md` §1). Public data lives there and
    /// nowhere else, which is what keeps every tenant out of reach of a
    /// caller with no token.
    fn anonymous_space(&self) -> Option<String> {
        Some(crate::provision::SYSTEM_SPACE.to_string())
    }

    fn caller_kind(&self, token: &str) -> ordo_api::CallerKind {
        // By its shape: such a token never verifies below, and one that
        // proves nothing is no person either.
        if peer_door::decides(token) {
            return ordo_api::CallerKind::Grantee;
        }
        let now = ordo_identity::Timestamp((self.now)());
        match ordo_identity::verify(&self.key, token, now) {
            Ok(c) if c.delegation.is_some() => ordo_api::CallerKind::Delegated,
            Ok(c) if c.capability.is_some() => ordo_api::CallerKind::Guest,
            _ => ordo_api::CallerKind::Person,
        }
    }

    /// A refusal the door made before `check` (no token, an unregistered
    /// op, a download that is off or closed to this caller), recorded as
    /// `check` records its own: to the space's stream when the token proves
    /// a principal related to the space, else the deployment's, and in the
    /// denial metric.
    fn record_refusal(
        &self,
        token: Option<&str>,
        space: Option<&str>,
        op: &str,
        why: ordo_api::DoorRefusal,
    ) {
        use ordo_api::DoorRefusal;
        use ordo_secevent::{RecordedDecision, Relationship, Subject};

        let at = (self.now)();
        let stamp = ordo_secevent::Stamp::new(
            ordo_commandlog::Timestamp(at),
            ordo_secevent::correlation::mint(),
        );
        let decision = match why {
            DoorRefusal::TokenMissing => RecordedDecision::TokenMissing,
            DoorRefusal::UnregisteredOp => RecordedDecision::UnregisteredOp,
            DoorRefusal::DownloadOff => RecordedDecision::DownloadOff,
            DoorRefusal::DownloadNotForCaller => RecordedDecision::DownloadNotForCaller,
            DoorRefusal::KeyFromBrowser => RecordedDecision::KeyFromBrowser,
        };
        let cspace = space.map(|s| ordo_commandlog::SpaceId(s.to_string()));
        // Another deployment's token: its person and grantee when the gate
        // saw it.
        if let Some(t) = token.filter(|t| peer_door::decides(t)) {
            let subject = self
                .peer
                .get()
                .and_then(|p| p.subject_of_token(t))
                .unwrap_or(Subject::Unverified);
            self.stream.deny(
                cspace.as_ref(),
                subject,
                op,
                decision,
                &stamp,
                Relationship::None,
            );
            self.metrics.deny(space.unwrap_or(""), "peer", "peer", op);
            return;
        }
        // A deployment token's holder, named by its `sub` when it verifies.
        if let Some(t) = token.filter(|t| ordo_identity::deployment_token::is_deployment_shape(t)) {
            match self.deployment_claims(t, at) {
                Ok(c) => {
                    self.stream.deny(
                        cspace.as_ref(),
                        deployment_access::subject(&c),
                        op,
                        decision,
                        &stamp,
                        Relationship::None,
                    );
                    self.metrics.deny(
                        space.unwrap_or(""),
                        &c.sub,
                        deployment_access::metric_kind(&c),
                        op,
                    );
                }
                Err(e) => {
                    self.stream.deny(
                        cspace.as_ref(),
                        Subject::Unverified,
                        op,
                        deployment_access::refused_as(&e),
                        &stamp,
                        Relationship::None,
                    );
                    self.metrics
                        .deny(space.unwrap_or(""), "unknown", "unverified", op);
                }
            }
            return;
        }
        let claims = token
            .and_then(|t| ordo_identity::verify(&self.key, t, ordo_identity::Timestamp(at)).ok());
        match claims {
            Some(claims) => {
                let (subject, kind) = if claims.capability.is_some() {
                    (Subject::capability(&claims.principal.0), "shared")
                } else if claims.delegation.is_some() {
                    (Subject::capability(&claims.principal.0), "delegated")
                } else {
                    (Subject::member(&claims.principal.0), "member")
                };
                let rel = cspace.as_ref().map_or(Relationship::None, |c| {
                    ordo_secevent::relationship(&self.engine, &claims, c)
                });
                self.stream
                    .deny(cspace.as_ref(), subject, op, decision, &stamp, rel);
                self.metrics
                    .deny(space.unwrap_or(""), &claims.principal.0, kind, op);
            }
            None => {
                // Nothing proven: the deployment's stream, with no name, as
                // `check` records an unverifiable token.
                let decision = match (token, why) {
                    (Some(_), DoorRefusal::TokenMissing) => RecordedDecision::TokenUnverifiable,
                    _ => decision,
                };
                self.stream.deny(
                    cspace.as_ref(),
                    Subject::Unverified,
                    op,
                    decision,
                    &stamp,
                    Relationship::None,
                );
                let kind = if token.is_some() {
                    "unverified"
                } else {
                    "anonymous"
                };
                self.metrics.deny(space.unwrap_or(""), "unknown", kind, op);
            }
        }
    }

    fn token_known(&self, token: &str) -> bool {
        use ordo_secevent::{RecordedDecision, Relationship, Subject};

        let at = (self.now)();
        // A deployment token opens no live stream: a stream carries app
        // data, which is outside the deployment realm.
        if ordo_identity::deployment_token::is_deployment_shape(token) {
            let stamp = ordo_secevent::Stamp::new(
                ordo_commandlog::Timestamp(at),
                ordo_secevent::correlation::mint(),
            );
            let (subject, decision, who, kind) = match self.deployment_claims(token, at) {
                Ok(c) => (
                    deployment_access::subject(&c),
                    RecordedDecision::OutsideDeploymentRealm,
                    c.sub.clone(),
                    deployment_access::metric_kind(&c),
                ),
                Err(e) => (
                    Subject::Unverified,
                    deployment_access::refused_as(&e),
                    "unknown".to_string(),
                    "unverified",
                ),
            };
            self.stream.deny(
                None,
                subject,
                LIVE_GATE_OP,
                decision,
                &stamp,
                Relationship::None,
            );
            self.metrics.deny("", &who, kind, LIVE_GATE_OP);
            return false;
        }
        if let Ok(claims) = ordo_identity::verify(&self.key, token, ordo_identity::Timestamp(at)) {
            // The same session check every op call runs (`session_ended`):
            // a logged-out, revoked or replayed session opens no stream.
            if !self.session_ended(&claims) {
                return true;
            }
            let stamp = ordo_secevent::Stamp::new(
                ordo_commandlog::Timestamp(at),
                ordo_secevent::correlation::mint(),
            );
            self.stream.deny(
                None,
                Subject::member(&claims.principal.0),
                LIVE_GATE_OP,
                RecordedDecision::SessionRevoked,
                &stamp,
                Relationship::None,
            );
            self.metrics
                .deny("", &claims.principal.0, "member", LIVE_GATE_OP);
            return false;
        }
        let stamp = ordo_secevent::Stamp::new(
            ordo_commandlog::Timestamp(at),
            ordo_secevent::correlation::mint(),
        );
        self.stream.deny(
            None,
            Subject::Unverified,
            LIVE_GATE_OP,
            RecordedDecision::TokenUnverifiable,
            &stamp,
            Relationship::None,
        );
        self.metrics.deny("", "unknown", "unverified", LIVE_GATE_OP);
        false
    }

    /// A person whose touch is too old for `op`, asked again after `check`
    /// denied. A deployment person: the realm table. An app session: the
    /// same checks `check` runs, with a touch made now. Either way the
    /// refusal then tells them how to give one (`ApiError::presence_required`).
    ///
    /// Never for a capability or delegated token: presence is not delegable,
    /// so it is not told to touch anything. Never for a token that does not
    /// verify or a session that ended: those keep the uniform denial.
    fn presence_required(&self, token: &str, space: &str, op: &str) -> bool {
        // A deleted space keeps the uniform denial: a touch reaches
        // nothing there.
        if self.erased(space) {
            return false;
        }
        if !ordo_identity::deployment_token::is_deployment_shape(token) {
            return self.session_presence_required(token, space, op);
        }
        let at = (self.now)();
        self.deployment_claims(token, at).is_ok_and(|c| {
            self.deployment_realm(&c, space, op, at) == deployment_access::Realm::PresenceRequired
        })
    }

    /// A grant pinned under one program version, called in a tenant now on
    /// another that disagrees (`plan-versions.md` §1.7): the refusal names
    /// both versions, the op and the entity, and what fixes it. Only for a
    /// verified capability token, whose holder already holds the grant; the
    /// engine reached this reason only after the grant's space, expiry and
    /// the token gate passed.
    /// A grant a move with dual writes killed (`plan-versions.md` §2.5):
    /// dead until consented again, so answered as a revoked share is, with
    /// both versions and the fix named. Only for a verified capability
    /// token, whose holder already holds the grant.
    fn grant_killed(&self, token: &str, space: &str, op: &str) -> Option<String> {
        use ordo_identity::access::{Decision, DenyReason};
        let now = ordo_identity::principal::Timestamp((self.now)());
        let claims = ordo_identity::verify(&self.key, token, now).ok()?;
        claims.capability.as_ref()?;
        let ispace = ordo_identity::principal::SpaceId(space.to_string());
        let Decision::Deny {
            reason: DenyReason::GrantKilledByMove { from, to },
            ..
        } = self.engine.check(&claims, &ispace, op, now)
        else {
            return None;
        };
        Some(format!(
            "`{op}`: this share was closed when the space moved from version {from} of the \
             program to {to}, and it stays closed now the space is back on {from}. Ask the \
             person who shared it to share it again (std.space.share)"
        ))
    }

    /// A deployment token at a door with no identity service to check it
    /// with ([`crate::identity_keys`]): the refusal names the settings. A
    /// token from another deployment is the door for those's to answer.
    ///
    /// Under `ordo dev`, whose door trusts a key of its own process, an app
    /// token on the deployment's own op is told which token does it.
    fn needs_deployment_token(&self, token: &str, space: &str, op: &str) -> Option<String> {
        let deployment_shape = ordo_identity::deployment_token::is_deployment_shape(token);
        let keys = self.deployment.get();
        if keys.is_some_and(|k| k.of_this_process())
            && !deployment_shape
            && self.closed_to_app_tokens(space, op)
        {
            return Some(format!(
                "`{op}` is the deployment's own, and this is an app token. Use the \
                 `deployment token` that `ordo dev` printed at startup"
            ));
        }
        (keys.is_none() && deployment_shape && !peer_door::decides(token)).then(|| {
            format!(
                "{}. To turn it on, {}",
                ordo_env::NO_IDENTITY_SERVICE,
                ordo_env::HOW_TO_TURN_ON_IDENTITY
            )
        })
    }

    /// Another deployment's call refused by name: the grantee, the op, and
    /// the grant line or setting that would allow it (step G3).
    fn peer_refused(&self, token: &str, space: &str, op: &str) -> Option<ordo_api::PeerRefused> {
        if !peer_door::decides(token) {
            return None;
        }
        let denied = |why: String| ordo_api::PeerRefused {
            code: ordo_api::ErrorCode::AccessDenied,
            why,
        };
        match self.peer_decision(token, space, op) {
            // The tenant named has not let the calling space in: its own
            // class, so a routine reading a tenant per row can skip that
            // row (owner, 2026-12-24). Every other refusal is of the call
            // as written.
            peer_door::PeerDecision::Refused {
                decision: ordo_secevent::RecordedDecision::GranteeNotLetIn,
                why,
                ..
            } => why.map(|why| ordo_api::PeerRefused {
                code: ordo_api::ErrorCode::TenantNotLetIn,
                why,
            }),
            peer_door::PeerDecision::Refused { why, .. } => why.map(denied),
            // The person may call the op, and it asks for a reauth, which a
            // call made for a person never carries (High, or
            // ORDO_STEP_UP_REQUIRED_OPS). Named, since the engine reaches
            // this reason only for a person whose role lists the op.
            peer_door::PeerDecision::OnBehalf {
                person, grantee, ..
            } => {
                use ordo_identity::access::{Decision, DenyReason};
                let claims = ordo_identity::TokenClaims {
                    principal: person,
                    capability: None,
                    client: None,
                    user_presence_at: None,
                    delegation: None,
                    session: None,
                };
                let ispace = ordo_identity::principal::SpaceId(space.to_string());
                let at = ordo_identity::Timestamp((self.now)());
                match self.engine.check(&claims, &ispace, op, at) {
                    Decision::Deny {
                        reason: DenyReason::StepUpRequired | DenyReason::StepUpStale { .. },
                        ..
                    } => Some(denied(format!(
                        "grantee `{grantee}`, op `{op}`: this deployment asks the person to \
                         reauth for this op, and a call made for a person carries no reauth. \
                         Fix: the person does it at this deployment, signed in; or the \
                         deployment owner lowers ORDO_SECURITY_LEVEL from high, or removes \
                         the op from ORDO_STEP_UP_REQUIRED_OPS"
                    ))),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Another deployment's chain, for the peer calls its op makes
    /// (step G5b).
    fn peer_chain(&self, token: &str) -> Vec<String> {
        if !peer_door::decides(token) {
            return Vec::new();
        }
        self.peer
            .get()
            .map(|p| p.chain_of(token))
            .unwrap_or_default()
    }

    /// Another deployment's calling space, for `std.space.setGrantee`
    /// (`plan-federation-service-spaces.md` I2).
    fn peer_from(&self, token: &str) -> Option<String> {
        if !peer_door::decides(token) {
            return None;
        }
        self.peer.get()?.from_of(token)
    }

    /// Answered by the served door ([`crate::runtime::SwappableAccess`]),
    /// which holds the tenants being set up. This engine knows of none.
    fn not_ready(&self, _token: &str, _space: &str) -> Option<u64> {
        None
    }

    /// Answered by the served door, which knows whether its last rebuild
    /// read every space. One engine is as current as its construction.
    fn behind(&self, _token: &str, _space: &str) -> bool {
        false
    }

    /// Answered by the served door, which holds the address table.
    async fn email_required(
        &self,
        _token: &str,
        _principal: &str,
        _op: &str,
    ) -> Option<ordo_api::EmailGate> {
        None
    }

    fn versions_disagree(&self, token: &str, space: &str, op: &str) -> Option<String> {
        use ordo_identity::access::{Decision, DenyReason};
        let now = ordo_identity::principal::Timestamp((self.now)());
        let claims = ordo_identity::verify(&self.key, token, now).ok()?;
        claims.capability.as_ref()?;
        let ispace = ordo_identity::principal::SpaceId(space.to_string());
        let reason = match self.engine.check(&claims, &ispace, op, now) {
            Decision::Deny { reason, .. } => reason,
            _ => return None,
        };
        let DenyReason::VersionsDisagree {
            pinned,
            serving,
            op: listed,
            entity,
            detail,
        } = reason
        else {
            return None;
        };
        let on = entity.map(|e| format!(" on `{e}`")).unwrap_or_default();
        Some(format!(
            "`{op}`: this share or grant was made under version {pinned} of the program and \
             the space is now on {serving}; the two disagree{on} for `{listed}` ({detail}). Ask \
             the person who shared it to share it again (std.space.share), or who approved an \
             agent to approve it again, or pin the space back \
             to {pinned} (ordo versions pin)"
        ))
    }

    fn check(&self, token: &str, space: &str, op: &str) -> AccessDecision {
        use ordo_identity::access::Decision;
        use ordo_identity::principal::{SpaceId, Timestamp};
        use ordo_secevent::{RecordedDecision, Relationship, Subject};

        let at = (self.now)();
        let now = Timestamp(at);
        // One correlation per door decision. It is the value a command group
        // for this request would carry, so the security entry and the chain
        // group join on it — see `ordo_secevent::correlation` for what that
        // reaches today and what it will reach when the trace and the
        // structured request log exist.
        let stamp = ordo_secevent::Stamp::new(
            ordo_commandlog::Timestamp(at),
            ordo_secevent::correlation::mint(),
        );
        // **A deployment token** (3 segments) is the identity service's, and
        // the realm table decides it (`plan-identity-service.md` 4.3). It
        // never reaches the HMAC verifier, and an app token never reaches
        // this branch.
        if peer_door::decides(token) {
            return self.check_peer(token, space, op, at, &stamp);
        }
        if ordo_identity::deployment_token::is_deployment_shape(token) {
            return self.check_deployment(token, space, op, at, &stamp);
        }
        let cspace = ordo_commandlog::SpaceId(space.to_string());
        let claims = match ordo_identity::verify(&self.key, token, now) {
            Ok(c) => c,
            Err(_) => {
                // Nothing to attribute: the token did not prove a principal.
                // The record says `Unverified` and carries no name, no
                // claimed subject and no token fingerprint — inventing an
                // attribution is worse than admitting there is none. The
                // metric agrees, in one bucket: a per-token series would let
                // a caller mint unbounded series by guessing.
                //
                // `Relationship::None` is the truthful input and also the
                // only safe one; `route` would send an unverified subject to
                // the deployment stream whatever were passed here, which is
                // the property that stops a stranger growing a space's
                // audit spine.
                self.stream.deny(
                    Some(&cspace),
                    Subject::Unverified,
                    op,
                    RecordedDecision::TokenUnverifiable,
                    &stamp,
                    Relationship::None,
                );
                self.metrics.deny(space, "unknown", "unverified", op);
                return AccessDecision::Deny;
            }
        };
        // **The logged-out token**, refused before the engine is asked
        // anything. Placed here and not earlier for one reason: the check
        // needs a session id, which only a verified token has. Placed here
        // and not later because a revoked session must be refused whatever
        // the op is, including an op the principal would otherwise be
        // allowed: the whole point of a logout is that it does not depend
        // on what is being asked for.
        //
        // The record names the session and not the principal in its op
        // field for the same reason the delegation gate names itself: this
        // is a gate, and `op` is the op the caller was reaching for, which
        // is the useful half.
        if self.session_ended(&claims) {
            self.stream.deny(
                Some(&cspace),
                Subject::member(&claims.principal.0),
                op,
                RecordedDecision::SessionRevoked,
                &stamp,
                ordo_secevent::relationship(&self.engine, &claims, &cspace),
            );
            self.metrics.deny(space, &claims.principal.0, "member", op);
            return AccessDecision::Deny;
        }
        // **A person the staging deployment allows opens a clone**
        // (`plan-versions.md` §3.4, Q12): named in `clone.readers`, signed in
        // to staging as themselves. They act as the clone's founding owner
        // and are recorded beside it. A cloned member's own sign-in never
        // reaches here as one: its link was not carried.
        if claims.capability.is_none()
            && claims.delegation.is_none()
            && !deployment_access::is_platform_op(op)
        {
            if let Some(member) = self
                .clones
                .get()
                .and_then(|c| c.opens_as(space, &claims.principal.0, false))
            {
                return AccessDecision::Allow {
                    principal: member,
                    agent: Some(claims.principal.0.clone()),
                    deployment: false,
                };
            }
        }
        // **A person the staging deployment allows may start a rehearsal**
        // (`plan-versions.md` §3.2, Q12): named in `clone.readers`, signed in
        // to staging as themselves, in the deployment's own space, for
        // `std.deployment.rehearse` alone. They act as themselves.
        if op == crate::rehearsals::REHEARSE
            && claims.capability.is_none()
            && claims.delegation.is_none()
            && self.console_home.get().is_some_and(|h| h == space)
            && self
                .clones
                .get()
                .is_some_and(|c| c.may_rehearse(&claims.principal.0))
        {
            return AccessDecision::allow(claims.principal.0.clone());
        }
        // **The deployment's own acts are its people's** (4.3). A role in the
        // deployment's own space is an app membership and gives none of them.
        if self.closed_to_app_tokens(space, op) {
            self.stream.deny(
                Some(&cspace),
                if claims.capability.is_some() {
                    Subject::capability(&claims.principal.0)
                } else {
                    Subject::member(&claims.principal.0)
                },
                op,
                RecordedDecision::OutsideDeploymentRealm,
                &stamp,
                ordo_secevent::relationship(&self.engine, &claims, &cspace),
            );
            self.metrics.deny(space, &claims.principal.0, "member", op);
            return AccessDecision::Deny;
        }
        let ispace = SpaceId(space.to_string());
        match self.engine.check(&claims, &ispace, op, now) {
            // **`$caller` is the member in this space** (E1): the row id the
            // engine holds for this person here. A token with no membership
            // that the engine still allowed is a capability token, and it
            // stays the principal it always was, which no guard can match to
            // a members row.
            Decision::Allow => {
                // The checks every allowed call meets, shared with the
                // door for another deployment's call for a person.
                if let Some(why) = self.refused_after_allow(&claims, space, op, false) {
                    let relationship = match why {
                        RecordedDecision::SecondStepRequired => {
                            ordo_secevent::relationship(&self.engine, &claims, &cspace)
                        }
                        _ => Relationship::None,
                    };
                    self.stream.deny(
                        Some(&cspace),
                        Subject::member(&claims.principal.0),
                        op,
                        why,
                        &stamp,
                        relationship,
                    );
                    self.metrics.deny(space, &claims.principal.0, "member", op);
                    return AccessDecision::Deny;
                }
                // **Under a delegation `$caller` is the delegator**
                // (`plan-delegation-surface.md` §7, increment 2). The engine
                // has just bounded this call by the delegator's live reach,
                // so the row guards answer for the same person: the agent
                // sees the delegator's rows and not one row more. The
                // agent rides beside, for the command log alone.
                let member = |p: &ordo_identity::principal::PrincipalId| {
                    self.engine
                        .member_id_of(&ispace, p)
                        .map(str::to_string)
                        .unwrap_or_else(|| p.0.clone())
                };
                match &claims.delegation {
                    Some(d) => AccessDecision::Allow {
                        principal: member(&d.delegator),
                        agent: Some(member(&claims.principal)),
                        deployment: false,
                    },
                    None => AccessDecision::allow(member(&claims.principal)),
                }
            }
            Decision::Deny { op, reason } => {
                let capability = claims.capability.is_some();
                // The **decision**, not the wire code: the wire answers one
                // uniform `access_denied` under non-enumerability, so every
                // distinction it erases has to survive here or the two
                // surfaces would be the same surface.
                let decision = RecordedDecision::from(&reason);
                // Members only. A denial reaches the space's own stream only
                // when this principal has a relationship with it; everyone
                // else lands in the deployment stream, where the operator's
                // abuse alerting lives.
                let rel = ordo_secevent::relationship(&self.engine, &claims, &cspace);
                self.stream.deny(
                    Some(&cspace),
                    if capability {
                        Subject::capability(&claims.principal.0)
                    } else {
                        Subject::member(&claims.principal.0)
                    },
                    &op,
                    decision,
                    &stamp,
                    rel,
                );
                // The principal is proven here, so the denial is
                // attributable — which is the whole point of the alert: a
                // sweep is one principal's denial rate across ops and
                // spaces, and it is invisible in any un-attributed count.
                self.metrics.deny(
                    space,
                    &claims.principal.0,
                    if capability { "capability" } else { "member" },
                    &op,
                );
                AccessDecision::Deny
            }
        }
    }
}
