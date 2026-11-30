//! The holder's door for other Ordo deployments
//! (`plan-federation-grants.md` 2, 3, 5 and 7, step G3).
//!
//! A **consumer** deployment calls this one, the **holder**, with a token
//! the identity service signed (`ordo_identity::peer_token`, step G2):
//!
//! - `typ` `ordo-peer+jwt`: on behalf of a person, `sub` the person,
//!   `act.sub` the consumer;
//! - `typ` `ordo-client+jwt`: the consumer as itself, `kind` `client`.
//!
//! Both carry `aud` `ordo-peer:<this handle>` and `chain`, the deployments
//! the call has passed through, the consumer last.
//!
//! # What the door checks
//!
//! In [`PeerDoor::admit`], once per token (the token gate, which may wait):
//!
//! 1. The signature with the identity service's keys
//!    ([`crate::identity_keys`]), the `typ`, the issuer of this
//!    deployment's sign-in connection to the service, the audience, the
//!    expiry. A signature that fails gets the door's uniform denial; every
//!    other refusal is named.
//! 2. The loop: a chain that already names this deployment is refused
//!    (rule 9).
//! 3. On behalf of a person, the person is resolved exactly as a direct
//!    sign-in through that connection resolves them: the authenticator
//!    `oidc:<connection>:<sub>`, the deployment's sign-up rules for a
//!    stranger (open sign-up makes a principal, invite-only refuses), its
//!    sign-up ceiling.
//!
//! In [`PeerDoor::decide`], on every op call (pure, in memory):
//!
//! 4. The consumer's grants in the version serving now: each `grant <name>`
//!    whose `ORDO_CONSUMER_<NAME>_CLIENT` is the consumer's id, and, on
//!    behalf of a person only, `grant provider <connection>`.
//! 5. The op must be in one of them. As itself it must be in a grant marked
//!    `as itself`, and reaches only the deployment's own space.
//!
//! Then the caller's own access rules decide: on behalf of a person, the
//! access engine for that person, as for a direct sign-in
//! (`IdentityAccess::check`).
//!
//! Every refusal after the signature names the consumer, the op and the
//! line or setting that would allow it, and reaches the caller through the
//! door's one error edge (`AccessChecker::peer_refused`).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};

use ordo_exec::Pool;
use ordo_identity::peer_token::{self, Expect, PeerClaims, PeerKind, PeerTokenError};
use ordo_identity::{AuthenticatorId, PrincipalId, Timestamp};
use ordo_secevent::{RecordedDecision, Subject, TokenFacts};
use sha2::{Digest, Sha256};

use crate::consumer_grants::{self, Expanded};
use crate::identity_keys::{IdentityKeys, DEFAULT_DEPLOYMENT, DEPLOYMENT_ENV, ISSUER_ENV};

/// What the security record names as the op for a refusal the token gate
/// decided, before any op is known.
pub const PEER_GATE_OP: &str = "peer-gate";
/// The most tokens the door remembers at once:
/// `ORDO_PEER_DOOR_MAX_TOKENS`. A token lives `ORDO_IDENTITY_PEER_TOKEN_SECS`
/// (300 by default). Only tokens the identity service signed are
/// remembered; at the cap the door forgets the expired ones, then one
/// refusal, then the admission that ends soonest, never all at once.
pub const MAX_TOKENS_ENV: &str = "ORDO_PEER_DOOR_MAX_TOKENS";
/// [`MAX_TOKENS_ENV`]'s default.
pub const DEFAULT_MAX_TOKENS: u64 = 4096;
/// How a setting is read: the process environment, or a test's map.
pub type Settings = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How far a holder's clock may sit behind the service's, for `iat`, in
/// seconds: `ORDO_PEER_DOOR_LEEWAY_SECS`.
pub const LEEWAY_SECS_ENV: &str = "ORDO_PEER_DOOR_LEEWAY_SECS";
/// [`LEEWAY_SECS_ENV`]'s default.
pub const DEFAULT_LEEWAY_SECS: u64 = 30;
/// The longest chain of deployments a token this door takes may carry, the
/// consumer included: `ORDO_PEER_MAX_CHAIN`.
pub const MAX_CHAIN_ENV: &str = "ORDO_PEER_MAX_CHAIN";

/// Where this deployment stands with the identity service, for peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSettings {
    /// This deployment's handle at the service (`ORDO_IDENTITY_DEPLOYMENT`).
    pub handle: String,
    /// `ordo-peer:<handle>`.
    pub audience: String,
    /// The issuer of [`Self::connection`], without a trailing `/`.
    pub issuer: String,
    /// The sign-in connection to Ordo's identity service: people are
    /// `oidc:<connection>:<sub>`, as a direct sign-in makes them.
    pub connection: String,
    /// [`MAX_TOKENS_ENV`].
    pub max_tokens: usize,
    /// [`LEEWAY_SECS_ENV`].
    pub leeway_secs: u64,
    /// [`MAX_CHAIN_ENV`].
    pub max_chain: usize,
}

impl PeerSettings {
    /// Read the settings. `Err` says why the door takes no calls from
    /// other deployments, naming the settings that fix it.
    pub fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Result<PeerSettings, String> {
        let methods = var("ORDO_AUTH_METHODS").unwrap_or_default();
        let found: Vec<String> = methods
            .split([',', ' '])
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .filter(|m| consumer_grants::provider_is_identity_service(m, var).is_ok())
            .map(str::to_string)
            .collect();
        let connection = match found.as_slice() {
            [one] => one.clone(),
            [] => {
                return Err(format!(
                    "this deployment takes no calls from other deployments: no sign-in \
                     connection in ORDO_AUTH_METHODS is Ordo's identity service. Fix: add an \
                     OIDC connection <name> with ORDO_AUTH_<NAME>_KIND=oidc and \
                     ORDO_AUTH_<NAME>_ISSUER set to {ISSUER_ENV}"
                ))
            }
            many => {
                return Err(format!(
                    "this deployment takes no calls from other deployments: {} sign-in \
                     connections are Ordo's identity service ({}), so a person's name here is \
                     not one. Fix: keep one",
                    many.len(),
                    many.join(", ")
                ))
            }
        };
        let issuer = var(&format!("{}ISSUER", crate::federation::prefix(&connection)))
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let handle = var(DEPLOYMENT_ENV)
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| DEFAULT_DEPLOYMENT.to_string());
        let whole = |name, default, min, max| {
            crate::peer_client::whole_setting(var, name, default, min, max).map_err(|why| {
                format!("this deployment takes no calls from other deployments: {why}")
            })
        };
        Ok(PeerSettings {
            audience: peer_token::audience(&handle),
            handle,
            issuer,
            connection,
            max_tokens: whole(MAX_TOKENS_ENV, DEFAULT_MAX_TOKENS, 16, 10_000_000)? as usize,
            leeway_secs: whole(LEEWAY_SECS_ENV, DEFAULT_LEEWAY_SECS, 0, 600)?,
            max_chain: whole(MAX_CHAIN_ENV, peer_token::DEFAULT_MAX_CHAIN as u64, 1, 64)? as usize,
        })
    }
}

/// What the token gate learned about one token.
#[derive(Debug, Clone)]
enum Admission {
    /// Verified, no loop, and (on behalf) the person resolved.
    Caller {
        claims: PeerClaims,
        /// The person's principal here, on behalf of a person.
        person: Option<PrincipalId>,
    },
    /// Refused before any op. `why` is `None` for a signature that failed:
    /// the uniform denial.
    Refused {
        decision: RecordedDecision,
        subject: Subject,
        why: Option<String>,
    },
}

/// The door's decision on one op call with a peer token.
#[derive(Debug, Clone)]
pub enum PeerDecision {
    /// The token gate never saw this token, or forgot it: the uniform
    /// denial.
    Unknown,
    /// Refused. `why` is `None` for the uniform denial.
    Refused {
        decision: RecordedDecision,
        subject: Subject,
        why: Option<String>,
    },
    /// On behalf of `person`; the access engine decides next.
    OnBehalf {
        person: PrincipalId,
        consumer: String,
        subject: Subject,
    },
    /// The consumer as itself, in the deployment's own space.
    AsItself { consumer: String, subject: Subject },
}

/// Why a person could not be resolved.
enum PersonRefusal {
    Named(String),
    /// The directory or the sign-up count could not be read: retry.
    Busy,
}

/// The holder's door for other deployments. One per deployment, shared by
/// every door the runtime installs, so a token the gate admitted is known
/// to the door that checks it.
pub struct PeerDoor {
    settings: Result<PeerSettings, String>,
    keys: Arc<IdentityKeys>,
    auth: Option<Arc<crate::auth::AuthState>>,
    pool: Option<Pool>,
    var: Settings,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The version serving when last read, and its expanded grants.
    grants: RwLock<(Option<String>, Arc<Vec<Expanded>>)>,
    /// Admissions by the token's SHA-256, with the token's `exp`.
    admitted: Mutex<HashMap<[u8; 32], (u64, Admission)>>,
}

impl PeerDoor {
    /// A door over the identity service's `keys`, resolving people through
    /// `auth`'s directory and reading grants from `pool`.
    pub fn new(
        keys: Arc<IdentityKeys>,
        auth: Option<Arc<crate::auth::AuthState>>,
        pool: Option<Pool>,
        var: Settings,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> PeerDoor {
        PeerDoor {
            settings: PeerSettings::from_vars(&*var),
            keys,
            auth,
            pool,
            var,
            now,
            grants: RwLock::new((None, Arc::new(Vec::new()))),
            admitted: Mutex::new(HashMap::new()),
        }
    }

    /// The settings, or why the door takes no peer calls.
    pub fn settings(&self) -> &Result<PeerSettings, String> {
        &self.settings
    }

    /// Hold `grants` as the serving version's, for a door with no pool.
    pub fn hold_grants(&self, version: &str, grants: Vec<Expanded>) {
        *self.grants.write().expect("peer grants") = (Some(version.to_string()), Arc::new(grants));
    }

    /// Read the serving version and, when it changed, its grants. A failed
    /// read keeps what is held and says so.
    async fn refresh_grants(&self) -> Result<(), String> {
        let Some(pool) = &self.pool else {
            return Ok(());
        };
        let active = crate::versions::Versions::on(pool)
            .active_version()
            .await
            .map_err(|e| e.to_string())?;
        if self.grants.read().expect("peer grants").0 == active {
            return Ok(());
        }
        let grants = match &active {
            Some(v) => consumer_grants::stored(pool, v)
                .await
                .map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        *self.grants.write().expect("peer grants") = (active, Arc::new(grants));
        Ok(())
    }

    fn key(token: &str) -> [u8; 32] {
        Sha256::digest(token.as_bytes()).into()
    }

    fn remembered(&self, token: &str, now: u64) -> Option<Admission> {
        let held = self.admitted.lock().expect("peer admissions");
        held.get(&Self::key(token))
            .filter(|(exp, _)| now < *exp)
            .map(|(_, a)| a.clone())
    }

    /// Remember what the gate decided for a token the identity service
    /// signed. A token whose signature failed is never remembered: anyone
    /// can make those, so they must not push out a caller's admission.
    /// At [`MAX_TOKENS_ENV`] the door forgets the expired tokens, then one
    /// refusal, then the admission that ends soonest; never all at once.
    fn remember(&self, token: &str, exp: u64, a: Admission) {
        let now = (self.now)();
        let max = self
            .settings
            .as_ref()
            .map(|s| s.max_tokens)
            .unwrap_or(DEFAULT_MAX_TOKENS as usize)
            .max(1);
        let key = Self::key(token);
        let mut held = self.admitted.lock().expect("peer admissions");
        if !held.contains_key(&key) && held.len() >= max {
            held.retain(|_, (e, _)| now < *e);
            if held.len() >= max {
                let first = held
                    .iter()
                    .min_by_key(|(_, (e, a))| (matches!(a, Admission::Caller { .. }), *e))
                    .map(|(k, _)| *k);
                if let Some(k) = first {
                    held.remove(&k);
                }
            }
        }
        held.insert(key, (exp, a));
    }

    /// The token gate's half: verify, check the chain, resolve the person,
    /// and remember the answer for the token's life. `Busy` when the
    /// grants, the directory or the sign-up count could not be read.
    ///
    /// `op` is the op the call names. On behalf of a person, the person's
    /// record here is made, and counted as a sign-up, only when the
    /// consumer's grant covers `op` (owner, 2026-11-30, ask 25): a refused
    /// call leaves nothing behind. Every op call, live or not, names its op
    /// (ask 27). `None` only where no op is called: the catalog and the
    /// interface, which list every op, and a shared stream's open and
    /// removal. Those make no record, and `decide` refuses an on-behalf op
    /// until a call naming a covered one comes.
    pub async fn admit(&self, token: &str, op: Option<&str>) -> ordo_api::TokenGate {
        let now = (self.now)();
        if let Err(e) = self.refresh_grants().await {
            eprintln!("peer door: the serving grants could not be read: {e}");
            return ordo_api::TokenGate::Busy;
        }
        match self.remembered(token, now) {
            // Admitted before for an op its grant did not cover: the person
            // is resolved now, if this op is covered.
            Some(Admission::Caller {
                claims,
                person: None,
            }) if claims.kind == PeerKind::OnBehalf
                && op.is_some_and(|o| self.covers(&claims.consumer, o)) =>
            {
                let Ok(settings) = &self.settings else {
                    return ordo_api::TokenGate::Pass;
                };
                return self.resolve(token, settings, claims, now).await;
            }
            Some(_) => return ordo_api::TokenGate::Pass,
            None => {}
        }
        self.keys.prepare(token).await;
        let settings = match &self.settings {
            Ok(s) => s,
            Err(why) => {
                // Named only to a caller the service did sign for, and
                // remembered only then: an unsigned token gets the uniform
                // denial at `decide`, as one the gate never saw.
                if self.keys.signature_holds(token) {
                    let a = Admission::Refused {
                        decision: RecordedDecision::PeerTokenRefused,
                        subject: Subject::Unverified,
                        why: Some(why.clone()),
                    };
                    self.remember(token, now + 60, a);
                }
                return ordo_api::TokenGate::Pass;
            }
        };
        let expect = Expect {
            issuer: &settings.issuer,
            audience: &settings.audience,
            now,
            leeway_secs: settings.leeway_secs,
            max_chain: settings.max_chain,
        };
        let claims = match self.keys.verify_peer(token, &expect) {
            Ok(c) => c,
            Err(e) => {
                // A signature that failed is not remembered: `decide` gives
                // it the uniform denial, as a token the gate never saw.
                let Some(why) = token_refusal(&e, settings) else {
                    return ordo_api::TokenGate::Pass;
                };
                let a = Admission::Refused {
                    decision: RecordedDecision::PeerTokenRefused,
                    subject: Subject::Unverified,
                    why: Some(why),
                };
                // Kept briefly: a signed token refused now is refused for
                // good.
                self.remember(token, now + 60, a);
                return ordo_api::TokenGate::Pass;
            }
        };
        let subject = subject_of(&claims, None);
        if claims.chain.contains(&settings.handle) {
            let shown = claims.chain.join(" → ");
            let a = Admission::Refused {
                decision: RecordedDecision::PeerLoop,
                subject,
                why: Some(format!(
                    "consumer `{}`: this call already passed through `{}` (chain {shown} → \
                     {}), and a chain that comes back to a deployment is refused. Fix: break \
                     the cycle of grants, so no deployment calls back into one the call came \
                     through",
                    claims.consumer, settings.handle, settings.handle
                )),
            };
            self.remember(token, claims.exp, a);
            return ordo_api::TokenGate::Pass;
        }
        // As itself, or on behalf for an op no grant of this consumer
        // covers: remembered with no person, so `decide` refuses the op by
        // name and nobody is signed up for it.
        if claims.kind == PeerKind::AsItself
            || !op.is_some_and(|o| self.covers(&claims.consumer, o))
        {
            let exp = claims.exp;
            self.remember(
                token,
                exp,
                Admission::Caller {
                    claims,
                    person: None,
                },
            );
            return ordo_api::TokenGate::Pass;
        }
        self.resolve(token, settings, claims, now).await
    }

    /// Does a grant of `consumer`, on behalf of a person, cover `op`?
    fn covers(&self, consumer: &str, op: &str) -> bool {
        self.grants_of(consumer, true)
            .iter()
            .any(|g| g.ops.iter().any(|o| o == op))
    }

    /// Resolve the person a token on behalf names, signing them up here
    /// when new, and remember the answer.
    async fn resolve(
        &self,
        token: &str,
        settings: &PeerSettings,
        claims: PeerClaims,
        now: u64,
    ) -> ordo_api::TokenGate {
        match self.person(settings, &claims.sub, now).await {
            Ok(p) => {
                let exp = claims.exp;
                self.remember(
                    token,
                    exp,
                    Admission::Caller {
                        claims,
                        person: Some(p),
                    },
                );
                ordo_api::TokenGate::Pass
            }
            Err(PersonRefusal::Busy) => ordo_api::TokenGate::Busy,
            Err(PersonRefusal::Named(why)) => {
                let a = Admission::Refused {
                    decision: RecordedDecision::ConsumerNotGranted,
                    subject: subject_of(&claims, None),
                    why: Some(format!("consumer `{}`: {why}", claims.consumer)),
                };
                self.remember(token, claims.exp, a);
                ordo_api::TokenGate::Pass
            }
        }
    }

    /// The person `sub` names, resolved as a direct sign-in through the
    /// connection resolves them.
    async fn person(
        &self,
        settings: &PeerSettings,
        sub: &str,
        now: u64,
    ) -> Result<PrincipalId, PersonRefusal> {
        let Some(auth) = &self.auth else {
            return Err(PersonRefusal::Named(
                "this deployment has no sign-in (ORDO_AUTH_METHODS), so it cannot tell who \
                 the person is. Fix: sign people in here through the identity service"
                    .into(),
            ));
        };
        let authenticator = AuthenticatorId(format!("oidc:{}:{sub}", settings.connection));
        let known = auth.lock_directory().principal_for(&authenticator);
        match known {
            Ok(Some(_)) => {}
            Ok(None) => {
                // A first call on behalf of a person is their sign-up here,
                // counted as one (`plan-auth-federated.md` 2.6).
                if let Some(signup) = auth.signup() {
                    match signup
                        .admit(crate::self_serve::Counted::Registration, now)
                        .await
                    {
                        Ok(()) => {}
                        Err(crate::self_serve::Refusal::DeploymentFull) => {
                            return Err(PersonRefusal::Named(
                                "the person is new here, and this deployment's sign-ups for \
                                 the hour are used. Fix: try again later, or raise its \
                                 sign-up ceiling"
                                    .into(),
                            ))
                        }
                        Err(crate::self_serve::Refusal::Unavailable(_)) => {
                            return Err(PersonRefusal::Busy)
                        }
                    }
                }
            }
            Err(_) => return Err(PersonRefusal::Busy),
        }
        let subject = ordo_identity::AuthenticatedSubject {
            authenticator,
            method: ordo_identity::AuthMethodKind::Oidc,
            attributes: Default::default(),
            presence: None,
            upstream_presence: None,
        };
        let mut dir = auth.lock_directory();
        match ordo_identity::sign_in_as(
            &mut dir,
            &subject,
            sub,
            Timestamp(now),
            ordo_identity::Onboarding::ByPolicy,
        ) {
            Ok(s) => Ok(s.principal),
            Err(ordo_identity::DirectoryError::NotInvited(_)) => Err(PersonRefusal::Named(
                "the person is not a member of this deployment, and its sign-up is invite-only \
                 (ORDO_AUTH_PROVISIONING). Fix: invite them here, or open sign-up"
                    .into(),
            )),
            Err(ordo_identity::DirectoryError::Deleted(_)) => Err(PersonRefusal::Named(
                "the person's account in this deployment was deleted".into(),
            )),
            Err(ordo_identity::DirectoryError::AuthenticatorRetired { .. }) => {
                Err(PersonRefusal::Named(
                    "a recovery retired the person's sign-in through the identity service \
                     here. Fix: the person signs in here directly"
                        .into(),
                ))
            }
            Err(ordo_identity::DirectoryError::StoreUnavailable(_)) => Err(PersonRefusal::Busy),
            Err(_) => Err(PersonRefusal::Named(
                "the person could not be signed in here".into(),
            )),
        }
    }

    /// The serving version and every grant that covers `consumer`, on
    /// behalf of a person or as itself: what `std.peer.grant` answers it
    /// (step G4).
    pub async fn grants_for(
        &self,
        consumer: &str,
    ) -> Result<(Option<String>, Vec<Expanded>), String> {
        self.refresh_grants().await?;
        let version = self.grants.read().expect("peer grants").0.clone();
        Ok((version, self.grants_of(consumer, true)))
    }

    /// The grants that cover `consumer`: each `grant <name>` whose
    /// `ORDO_CONSUMER_<NAME>_CLIENT` is its id, and, on behalf of a person,
    /// `grant provider <connection>`.
    fn grants_of(&self, consumer: &str, on_behalf: bool) -> Vec<Expanded> {
        let held = self.grants.read().expect("peer grants").1.clone();
        let connection = self.settings.as_ref().ok().map(|s| s.connection.as_str());
        held.iter()
            .filter(|g| {
                if g.provider {
                    on_behalf && Some(g.name.as_str()) == connection
                } else {
                    (self.var)(&consumer_grants::client_env(&g.name))
                        .is_some_and(|id| id.trim() == consumer)
                }
            })
            .cloned()
            .collect()
    }

    /// The decision on `op` in `space` for a token the gate admitted.
    /// `home` is the deployment's own space, the only one a call as itself
    /// reaches.
    pub fn decide(&self, token: &str, space: &str, op: &str, home: Option<&str>) -> PeerDecision {
        let now = (self.now)();
        let (claims, person) = match self.remembered(token, now) {
            None => return PeerDecision::Unknown,
            Some(Admission::Refused {
                decision,
                subject,
                why,
            }) => {
                return PeerDecision::Refused {
                    decision,
                    subject,
                    why,
                }
            }
            Some(Admission::Caller { claims, person }) => (claims, person),
        };
        // A remembered token past its `exp` is not remembered: checked by
        // `remembered`, so expiry holds on every call, not only the first.
        let subject = subject_of(&claims, person.as_ref());
        let consumer = claims.consumer.clone();
        let refuse = |why: String| PeerDecision::Refused {
            decision: RecordedDecision::ConsumerNotGranted,
            subject: subject.clone(),
            why: Some(format!("consumer `{consumer}`, op `{op}`: {why}")),
        };
        let on_behalf = claims.kind == PeerKind::OnBehalf;
        // What the consumer's apply asks (step G4): its own grant, and the
        // ops it calls. Any consumer a grant covers, as itself, in the
        // deployment's own space.
        if crate::peer_ops::CONSUMER_OPS.contains(&op)
            && !self.grants_of(&consumer, true).is_empty()
        {
            if on_behalf {
                return refuse(
                    "this op answers a deployment calling as itself. Fix: ask the identity \
                     service for a client token (`client_credentials`)"
                        .into(),
                );
            }
            if home != Some(space) {
                return refuse(format!(
                    "this op answers only in this deployment's own space{}, and this call \
                     named `{space}`. Fix: set ORDO_PEER_<NAME>_SPACE to it",
                    home.map(|h| format!(" `{h}`")).unwrap_or_default()
                ));
            }
            return PeerDecision::AsItself {
                consumer: consumer.clone(),
                subject: subject.clone(),
            };
        }
        let grants = self.grants_of(&consumer, on_behalf);
        if grants.is_empty() {
            let names = self.grant_names();
            return refuse(format!(
                "`{consumer}` is not a consumer of this deployment: no grant is tied to it{}. \
                 Fix: set ORDO_CONSUMER_<NAME>_CLIENT={consumer} for the grant it should use{}",
                if on_behalf {
                    ""
                } else {
                    ", and a `grant provider` covers calls on behalf of a person only"
                },
                if names.is_empty() {
                    String::from(", after adding a `grant <name> { … }` block")
                } else {
                    format!(" ({})", names.join(", "))
                }
            ));
        }
        match claims.kind {
            PeerKind::OnBehalf => {
                if !grants.iter().any(|g| g.ops.iter().any(|o| o == op)) {
                    let g = &grants[0];
                    return refuse(format!(
                        "`{}` does not grant it. Fix: add the line `{op}` to `{}` in this \
                         deployment's file, and apply",
                        g.header(),
                        g.header()
                    ));
                }
                let Some(person) = person else {
                    return PeerDecision::Unknown;
                };
                PeerDecision::OnBehalf {
                    person,
                    consumer,
                    subject,
                }
            }
            PeerKind::AsItself => {
                if !grants
                    .iter()
                    .any(|g| g.as_itself && g.ops.iter().any(|o| o == op))
                {
                    return refuse(unreachable_as_itself(&grants, op));
                }
                if home != Some(space) {
                    return refuse(format!(
                        "a call as itself reaches only this deployment's own space{}, and this \
                         one named `{space}`. Fix: call on behalf of a person for a tenant's \
                         data",
                        home.map(|h| format!(" `{h}`")).unwrap_or_default()
                    ));
                }
                PeerDecision::AsItself { consumer, subject }
            }
        }
    }

    /// The chain of a token the gate admitted: the deployments the call
    /// passed through, oldest first, the consumer last. Every peer call the
    /// op makes passes it on (step G5b), so a cycle comes back here, or to
    /// any deployment on it, and is refused as a loop at once.
    pub fn chain_of(&self, token: &str) -> Vec<String> {
        match self.remembered(token, (self.now)()) {
            Some(Admission::Caller { claims, .. }) => claims.chain,
            _ => Vec::new(),
        }
    }

    /// The record's subject for a peer token, when the gate saw it.
    pub fn subject_of_token(&self, token: &str) -> Option<Subject> {
        match self.remembered(token, (self.now)())? {
            Admission::Caller { claims, person } => Some(subject_of(&claims, person.as_ref())),
            Admission::Refused { subject, .. } => Some(subject),
        }
    }

    fn grant_names(&self) -> Vec<String> {
        let held = self.grants.read().expect("peer grants").1.clone();
        let names: BTreeSet<String> = held
            .iter()
            .filter(|g| !g.provider)
            .map(|g| consumer_grants::client_env(&g.name))
            .collect();
        names.into_iter().collect()
    }
}

/// Why a consumer's call as itself is refused: no grant it holds is marked
/// `as itself` and opens `op`.
fn unreachable_as_itself(grants: &[Expanded], op: &str) -> String {
    match grants.iter().find(|g| g.ops.iter().any(|o| o == op)) {
        Some(g) => format!(
            "it called as itself, and `{}` allows calls on behalf of a person only. Fix: write \
             `grant {} as itself {{ … }}` in this deployment's file, and apply",
            g.header(),
            g.name
        ),
        None => format!(
            "no grant marked `as itself` opens it to the consumer. Fix: add the line `{op}` to \
             a grant marked `as itself` (`grant <name> as itself {{ … }}`), and apply"
        ),
    }
}

/// The named refusal for a token that failed after its signature held, or
/// `None` for the uniform denial.
fn token_refusal(e: &PeerTokenError, s: &PeerSettings) -> Option<String> {
    let p = crate::federation::prefix(&s.connection);
    match e {
        PeerTokenError::Unverifiable(_) => None,
        PeerTokenError::Malformed(why) => Some(format!(
            "the token's claims do not fit its type ({why}). Fix: ask the identity service \
             for a new one"
        )),
        PeerTokenError::WrongIssuer(iss) => Some(format!(
            "the token was issued by `{iss}`, and this deployment trusts `{}` ({p}ISSUER). \
             Fix: ask the identity service this deployment signs in through",
            s.issuer
        )),
        PeerTokenError::WrongAudience(aud) => Some(format!(
            "the token is for `{aud}`, and this deployment is `{}` ({DEPLOYMENT_ENV}). Fix: \
             ask the identity service for a token with audience `{}`",
            s.audience, s.handle
        )),
        PeerTokenError::Expired(exp) => Some(format!(
            "the token expired at {exp}. Fix: exchange a new one"
        )),
        PeerTokenError::NotYetValid => Some(format!(
            "the token was issued in the future by this deployment's clock, past \
             {LEEWAY_SECS_ENV} ({} seconds). Fix: check the clocks of this deployment and the \
             identity service, or raise {LEEWAY_SECS_ENV}",
            s.leeway_secs
        )),
        PeerTokenError::ChainTooLong(n) => Some(format!(
            "the call passed through {n} deployments, and this deployment takes at most {} \
             ({MAX_CHAIN_ENV}). Fix: break the chain of grants, or raise {MAX_CHAIN_ENV}",
            s.max_chain
        )),
    }
}

/// The record's subject: the person (their principal here when known) or
/// the consumer, with the consumer and the token's id beside it.
fn subject_of(claims: &PeerClaims, person: Option<&PrincipalId>) -> Subject {
    let (who, kind) = match claims.kind {
        PeerKind::OnBehalf => (
            person
                .map(|p| p.0.clone())
                .unwrap_or_else(|| claims.sub.clone()),
            "peer-person",
        ),
        PeerKind::AsItself => (format!("consumer:{}", claims.consumer), "peer-client"),
    };
    Subject::deployment(
        &who,
        TokenFacts {
            kind: kind.to_string(),
            client: claims.consumer.clone(),
            sid: claims.jti.clone(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn the_settings_find_the_one_connection_to_the_identity_service() {
        let s = PeerSettings::from_vars(&env(&[
            ("ORDO_AUTH_METHODS", "passkey, ids"),
            ("ORDO_AUTH_IDS_KIND", "oidc"),
            ("ORDO_AUTH_IDS_ISSUER", "https://ids.example/"),
            ("ORDO_IDENTITY_ORIGIN", "https://ids.example"),
            ("ORDO_IDENTITY_DEPLOYMENT", "notes"),
        ]))
        .unwrap();
        assert_eq!(s.connection, "ids");
        assert_eq!(s.issuer, "https://ids.example");
        assert_eq!(s.audience, "ordo-peer:notes");

        let none = PeerSettings::from_vars(&env(&[("ORDO_AUTH_METHODS", "passkey")]));
        assert!(none.unwrap_err().contains("ORDO_AUTH_<NAME>_KIND=oidc"));
    }
}
