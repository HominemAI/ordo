//! The granter's door for other Ordo deployments
//! (`plan-federation-grants.md` 2, 3, 5 and 7, step G3).
//!
//! A **grantee** deployment calls this one, the **granter**, with a token
//! the identity service signed (`ordo_identity::peer_token`, step G2):
//!
//! - `typ` `ordo-peer+jwt`: on behalf of a person, `sub` the person,
//!   `act.sub` the grantee;
//! - `typ` `ordo-client+jwt`: the grantee as itself, `kind` `client`.
//!
//! Both carry `aud` `ordo-peer:<this handle>` and `chain`, the deployments
//! the call has passed through, the grantee last.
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
//! 4. The grantee's grants in the version serving now: each `grant <name>`
//!    whose `ORDO_GRANTEE_<NAME>_CLIENT` is the grantee's id, and, on
//!    behalf of a person only, `grant provider <connection>`.
//! 5. The op must be in one of them. As itself it must be in a grant marked
//!    `as itself`, and reaches the deployment's own space, or a tenant
//!    that let the token's calling space (`from`) in
//!    (`plan-federation-service-spaces.md` I3, [`LetIn`]). A call into a
//!    tenant with no `from` is refused, naming the upgrade. No row, a row
//!    for another calling space, a row turned off and no such space get one
//!    answer; the door gives an erased space the same
//!    (`IdentityAccess::peer_decision`).
//!
//! # An API key is the second proof
//!
//! A program that is no Ordo deployment presents an API key
//! (`crate::grant_keys`, `design-public-path.md` §7). The proof is the
//! key's secret, checked against the keys this replica holds in memory
//! ([`HeldKeys`]); the caller it names is the key, as itself, and
//! [`PeerDoor::decide`] answers it as it answers a grantee. A key reads no
//! database on a call: its grants are read again with the keys, on
//! `ordo.members` and the access refresh tick ([`PeerDoor::reload_held`]).
//! What only a key has, its narrowing, is asked before that
//! ([`PeerDoor::decide_call`]). When the keys or the grants cannot be read
//! again, a key is served for `ORDO_DOOR_STALE_GRACE_SECS` more, as a
//! space's last good member list is, and then for no call.
//!
//! Then the caller's own access rules decide: on behalf of a person, the
//! access engine for that person, as for a direct sign-in
//! (`IdentityAccess::check`).
//!
//! Every refusal after the signature names the grantee, the op and the
//! line or setting that would allow it, and reaches the caller through the
//! door's one error edge (`AccessChecker::peer_refused`).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ordo_exec::Pool;
use ordo_identity::peer_token::{Expect, PeerClaims, PeerKind, PeerTokenError};
use ordo_identity::{AuthenticatorId, PrincipalId, Timestamp};
use ordo_secevent::{RecordedDecision, Subject, TokenFacts};
use sha2::{Digest, Sha256};

use crate::grant_keys::{self, HeldKey, HeldKeys, KeyRow};
use crate::grantee_grants::{self, Expanded};
use crate::identity_keys::{IdentityKeys, DEPLOYMENT_ENV};
pub use crate::peer_settings::{
    PeerSettings, Settings, DEFAULT_LEEWAY_SECS, DEFAULT_MAX_TOKENS, LEEWAY_SECS_ENV,
    MAX_CHAIN_ENV, MAX_TOKENS_ENV,
};
use crate::space_grantees::LetIn;
use crate::stale_grace::{stale_grace_from, LastRead, STALE_GRACE_SETTING};

/// What the security record names as the op for a refusal the token gate
/// decided, before any op is known.
pub const PEER_GATE_OP: &str = "peer-gate";

/// Does this door decide for `token`: another deployment's, or an API key?
/// By its shape alone.
pub fn decides(token: &str) -> bool {
    ordo_identity::peer_token::is_peer_shape(token) || grant_keys::is_key_shape(token)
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
        grantee: String,
        subject: Subject,
    },
    /// The grantee as itself, in the deployment's own space.
    AsItself { grantee: String, subject: Subject },
    /// The grantee as itself, in a tenant that let its calling space `from`
    /// in (I3). The door still checks the space was not erased, and that
    /// the op asks no reauth ([`LET_IN_PASSES_REAUTH`]).
    LetIn {
        grantee: String,
        from: String,
        subject: Subject,
    },
}

/// Does an op that asks for a reauth (security level High, or named in
/// `ORDO_STEP_UP_REQUIRED_OPS`) answer a grantee's call a tenant let in?
/// No, as ruled (2026-12-15, board
/// `federation-service-calls-past-own-space`, ask 4): a grantee's call is
/// answered except on an op that asks for a reauth. It carries no person.
/// The one place this is decided (`IdentityAccess::peer_decision`).
pub const LET_IN_PASSES_REAUTH: bool = false;

/// The one answer for a call as itself into a tenant that has not let its
/// calling space in: no row, a row for another calling space, a row turned
/// off, an erased space and no such space alike. It names no space.
pub fn not_let_in(grantee: &str, op: &str, from: &str, subject: Subject) -> PeerDecision {
    PeerDecision::Refused {
        decision: RecordedDecision::GranteeNotLetIn,
        subject,
        why: Some(format!(
            "grantee `{grantee}`, op `{op}`: the space named has not let in calling space \
             `{from}`. Fix: an owner of that space lets it in from `{grantee}` \
             (std.space.setGrantee), or at this deployment"
        )),
    }
}

/// Why a person could not be resolved.
enum PersonRefusal {
    Named(String),
    /// The directory or the sign-up count could not be read: retry.
    Busy,
}

/// The granter's door for other deployments. One per deployment, shared by
/// every door the runtime installs, so a token the gate admitted is known
/// to the door that checks it.
pub struct PeerDoor {
    settings: Result<PeerSettings, String>,
    /// The identity service's keys. `None` with no identity service: the
    /// door then answers API keys and refuses every deployment's token.
    keys: Option<Arc<IdentityKeys>>,
    auth: Option<Arc<crate::auth::AuthState>>,
    pool: Option<Pool>,
    var: Settings,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The version serving when last read, and its expanded grants.
    grants: RwLock<(Option<String>, Arc<Vec<Expanded>>)>,
    /// Told when the grants held change ([`PeerDoor::on_grants_changed`]).
    changed: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Admissions by the token's SHA-256, with the token's `exp`.
    admitted: Mutex<HashMap<[u8; 32], (u64, Admission)>>,
    /// The calling spaces each tenant let in, held on this replica (I3).
    let_in: Arc<LetIn>,
    /// The API keys issued here, held on this replica.
    grant_keys: Arc<HeldKeys>,
    /// How long keys are served while a read of `grant_keys` or `grants`
    /// keeps failing: the memberships' own setting
    /// ([`STALE_GRACE_SETTING`]).
    grace: Duration,
    keys_read: LastRead,
    grants_read: LastRead,
    let_in_read: LastRead,
    /// Held while a new version's grants are read and installed, so an
    /// older read never replaces a newer one.
    reading_grants: tokio::sync::Mutex<()>,
    /// Tests only: how far the clock of `grace` is moved forward.
    skew: Mutex<Duration>,
}

impl PeerDoor {
    /// A door over the identity service's `keys`, resolving people through
    /// `auth`'s directory and reading grants from `pool`.
    pub fn new(
        keys: impl Into<Option<Arc<IdentityKeys>>>,
        auth: Option<Arc<crate::auth::AuthState>>,
        pool: Option<Pool>,
        var: Settings,
        now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> PeerDoor {
        // The boot has refused a value that does not read.
        let grace = stale_grace_from(var(STALE_GRACE_SETTING).as_deref()).unwrap_or(Duration::ZERO);
        PeerDoor {
            settings: PeerSettings::from_vars(&*var),
            keys: keys.into(),
            auth,
            pool,
            var,
            now,
            grants: RwLock::new((None, Arc::new(Vec::new()))),
            changed: std::sync::OnceLock::new(),
            admitted: Mutex::new(HashMap::new()),
            let_in: Arc::new(LetIn::new()),
            grant_keys: Arc::new(HeldKeys::default()),
            grace,
            keys_read: LastRead::default(),
            grants_read: LastRead::default(),
            let_in_read: LastRead::default(),
            reading_grants: tokio::sync::Mutex::new(()),
            skew: Mutex::new(Duration::ZERO),
        }
    }

    /// Tests only: move the clock of the grace forward.
    pub fn advance_grace_clock(&self, by: Duration) {
        *self.skew.lock().expect("skew") += by;
    }

    fn grace_now(&self) -> Instant {
        Instant::now() + *self.skew.lock().expect("skew")
    }

    /// Have the keys, the grants or the tenants' lists gone unread for longer
    /// than the grace? No key is admitted then: one may be revoked, its grant
    /// gone, or a tenant may have turned it off.
    fn keys_too_old(&self) -> bool {
        let now = self.grace_now();
        [&self.keys_read, &self.grants_read, &self.let_in_read]
            .iter()
            .any(|r| r.too_old(now, self.grace))
    }

    /// The key `token` proves, from what this replica holds.
    fn proved(&self, token: &str) -> Option<Arc<HeldKey>> {
        if self.keys_too_old() {
            return None;
        }
        self.grant_keys.prove(token)
    }

    /// Does an op that asks for a reauth answer an API key
    /// (`ORDO_GRANT_KEYS_PASS_REAUTH`)? Off by default.
    pub fn keys_pass_reauth(&self) -> bool {
        self.switched_on(grant_keys::PASS_REAUTH_ENV)
    }

    fn switched_on(&self, setting: &str) -> bool {
        ordo_env::switch_from((self.var)(setting).as_deref(), false).unwrap_or(false)
    }

    /// Is `name` a live API key narrowed to reads?
    pub fn is_read_only_key(&self, name: &str) -> bool {
        grant_keys::is_key_name(name)
            && self
                .grant_keys
                .live_named(name, (self.now)())
                .is_some_and(|k| k.row().narrowing.read_only)
    }

    /// Why the boot stops: a grant of the serving version tied by its
    /// setting to a deployment whose handle is an API key's name. The door
    /// would refuse its every call, so it is said before any is made.
    pub fn grant_tied_to_a_key_name(&self) -> Option<String> {
        let held = self.grants.read().expect("peer grants").1.clone();
        held.iter()
            .filter(|g| !g.provider)
            .find_map(|g| grantee_grants::tied_to_a_key_name(&g.name, &*self.var))
    }

    /// The API keys this replica holds: given to `std.deployment.issueKey`
    /// and `revokeKey`, so a change written here is held at once.
    pub fn grant_keys(&self) -> Arc<HeldKeys> {
        self.grant_keys.clone()
    }

    /// The calling spaces let in, as this replica holds them: given to
    /// `std.space.setGrantee`, so a change written here is held at once.
    pub fn let_in(&self) -> Arc<LetIn> {
        self.let_in.clone()
    }

    /// Read what this door holds again from the deployment's database: the
    /// calling spaces let in, the API keys and the serving grants. With the
    /// memberships, on `ordo.members` and the access refresh tick, so a row
    /// another replica turned off or a key it revoked refuses here too. A
    /// failed read keeps what is held and says so.
    pub async fn reload_held(&self) {
        let Some(pool) = &self.pool else {
            return;
        };
        match self.let_in.reload(pool).await {
            Ok(_) => self.let_in_read.worked(),
            Err(e) => {
                let e = ordo_exec::store_fault(e);
                self.let_in_read
                    .failed(e.class().may_retry(), self.grace_now());
                eprintln!(
                    "peer door: the calling spaces let in could not be read again ({}): {e}; \
                     {}",
                    e.class(),
                    self.let_in_read.meanwhile(self.grace_now(), self.grace)
                );
            }
        }
        match self.grant_keys.reload(pool, (self.now)()).await {
            Ok(_) => self.keys_read.worked(),
            Err(e) => {
                self.keys_read.failed(e.is_passing(), self.grace_now());
                eprintln!(
                    "peer door: the API keys could not be read again ({e}); {}",
                    self.keys_read.meanwhile(self.grace_now(), self.grace)
                );
            }
        }
        // An API key's call reads no database, so its grants come from here.
        if let Err(e) = self.refresh_grants().await {
            eprintln!(
                "peer door: the serving grants could not be read again ({}): {e}; {}",
                e.class(),
                self.grants_read.meanwhile(self.grace_now(), self.grace)
            );
        }
    }

    /// The grantees a tenant let in that may call `op` in `space`, each
    /// with its calling space: what `std.space.callersOf` adds. An API key's
    /// narrowing counts too; `reads` says whether the op only reads there.
    pub fn let_in_callers(&self, space: &str, op: &str, reads: bool) -> Vec<(String, String)> {
        let narrowed_away = |name: &str| {
            self.grant_keys
                .live_named(name, (self.now)())
                .is_some_and(|k| {
                    let narrowing = &k.row().narrowing;
                    !narrowing.reaches(space) || (narrowing.read_only && !reads)
                })
        };
        self.let_in
            .of(space)
            .into_iter()
            .filter(|(grantee, _)| !narrowed_away(grantee))
            .filter(|(grantee, _)| {
                self.grants_of(grantee, false)
                    .iter()
                    .any(|g| g.as_itself && g.ops.iter().any(|o| o == op))
            })
            .collect()
    }

    /// **Tell `f` whenever the grants this door holds change** (step G10):
    /// the one place a grantee's live read of `std.peer.grant` learns that
    /// its answer moved. The runtime signals that read on this node. Every
    /// way the serving version changes reaches it: the door reads the
    /// version at each peer call and at each re-check of an open stream
    /// (`ORDO_LIVE_RECHECK_SECS`, and at once after an activation), whether
    /// or not this node loaded the new version. Set once; later calls do
    /// nothing.
    pub fn on_grants_changed(&self, f: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.changed.set(f);
    }

    /// Hold `grants` as `version`'s, and tell [`Self::on_grants_changed`]
    /// when the version moved.
    fn hold(&self, version: Option<String>, grants: Vec<Expanded>) {
        let moved = {
            let mut held = self.grants.write().expect("peer grants");
            let moved = held.0 != version;
            *held = (version, Arc::new(grants));
            moved
        };
        if moved {
            if let Some(f) = self.changed.get() {
                f();
            }
        }
    }

    /// The settings, or why the door takes no peer calls.
    pub fn settings(&self) -> &Result<PeerSettings, String> {
        &self.settings
    }

    /// Hold `grants` as the serving version's, for a door with no pool.
    pub fn hold_grants(&self, version: &str, grants: Vec<Expanded>) {
        self.hold(Some(version.to_string()), grants);
    }

    /// Read the serving version and, when it changed, its grants. A failed
    /// read keeps what is held and says so, its store's class kept.
    async fn refresh_grants(&self) -> Result<(), ordo_fault::StoreFault> {
        let read = self.read_grants().await;
        match &read {
            Ok(()) => self.grants_read.worked(),
            Err(e) => self
                .grants_read
                .failed(e.class().may_retry(), self.grace_now()),
        }
        read
    }

    async fn read_grants(&self) -> Result<(), ordo_fault::StoreFault> {
        let Some(pool) = &self.pool else {
            return Ok(());
        };
        let versions = crate::versions::Versions::on(pool);
        // Asked first, so the lock is never held while the database answers.
        let active = versions.active_version().await?;
        if self.grants.read().expect("peer grants").0 == active {
            return Ok(());
        }
        let _one = self.reading_grants.lock().await;
        let active = versions.active_version().await?;
        let grants = match &active {
            Some(v) => grantee_grants::stored(pool, v)
                .await
                .map_err(ordo_exec::store_fault)?,
            None => Vec::new(),
        };
        self.hold(active, grants);
        Ok(())
    }

    fn key(token: &str) -> [u8; 32] {
        Sha256::digest(token.as_bytes()).into()
    }

    /// What the gate knows of `token`: an API key's proof, or a
    /// deployment's token it admitted.
    fn remembered(&self, token: &str, now: u64) -> Option<Admission> {
        if grant_keys::is_key_shape(token) {
            return self.proved(token).map(|k| self.by_key(&k, now));
        }
        let held = self.admitted.lock().expect("peer admissions");
        held.get(&Self::key(token))
            .filter(|(exp, _)| now < *exp)
            .map(|(_, a)| a.clone())
    }

    /// The admission of a proved API key. Asked on every call and never
    /// remembered: a remembered admission would outlive a revocation. A
    /// secret no held key has gets the uniform denial before this.
    fn by_key(&self, key: &HeldKey, now: u64) -> Admission {
        let row = key.row();
        let claims = key_claims(row);
        let ended = match row.state(now) {
            "live" => {
                let held = self.grants.read().expect("peer grants").1.clone();
                let there = held.iter().any(|g| !g.provider && g.name == row.grant);
                (!there).then(|| {
                    format!(
                        "its grant is not in the version serving now. Fix: put `grant {} as \
                         itself {{ … }}` back in this deployment's file, and apply; or issue a \
                         key under another grant",
                        row.grant
                    )
                })
            }
            state => Some(format!(
                "it is {state}. Fix: issue another ({})",
                grant_keys::ISSUE
            )),
        };
        match ended {
            None => Admission::Caller {
                claims,
                person: None,
            },
            Some(why) => Admission::Refused {
                decision: RecordedDecision::GranteeNotGranted,
                subject: subject_of(&claims, None),
                why: Some(format!("API key `{}`: {why}", row.name)),
            },
        }
    }

    /// Is this API key sent from a browser where the deployment does not
    /// allow it (`ORDO_GRANT_KEYS_FROM_BROWSERS`)? Asked only of a request
    /// with a browser's headers, and `false` for a key that proves nothing:
    /// it gets the uniform denial.
    pub fn refuses_from_browser(&self, token: &str) -> bool {
        !self.switched_on(grant_keys::FROM_BROWSERS_ENV) && self.proved(token).is_some()
    }

    /// How long the log stays quiet about a refusal it has just said: the
    /// security record's own quiet gap (`ORDO_SECLOG_COLLAPSE_SECS`).
    pub fn log_gap(&self) -> Duration {
        let raw = (self.var)(ordo_secevent::collapse::WINDOW_SECS_ENV);
        Duration::from_secs(
            ordo_secevent::collapse::window_secs_from(raw.as_deref())
                .unwrap_or(ordo_secevent::collapse::DEFAULT_WINDOW_SECS),
        )
    }

    /// The refusal of a call a live key's narrowing leaves out, by name, or
    /// `None` for [`PeerDoor::decide`] to answer. It opens nothing. An op
    /// the grant itself does not open is `decide`'s to refuse, as for any
    /// grantee.
    fn outside_its_narrowing(
        &self,
        key: &HeldKey,
        space: &str,
        op: &str,
        home: Option<&str>,
        reads: impl FnOnce() -> bool,
    ) -> Option<PeerDecision> {
        let row = key.row();
        if op == crate::peer_ops::RECORD_USE {
            return Some(PeerDecision::Refused {
                decision: RecordedDecision::GranteeNotGranted,
                subject: subject_of(&key_claims(row), None),
                why: Some(format!(
                    "API key `{}`, op `{op}`: this op answers a grantee deployment's apply, and \
                     a key has none",
                    row.name
                )),
            });
        }
        let refuse = |why: String| {
            Some(PeerDecision::Refused {
                decision: RecordedDecision::GranteeNotGranted,
                subject: subject_of(&key_claims(row), None),
                why: Some(format!(
                    "API key `{}`, op `{op}`: {why}. Fix: issue a key without that narrowing ({})",
                    row.name,
                    grant_keys::ISSUE
                )),
            })
        };
        if !row.narrowing.reaches(space) {
            return refuse(format!(
                "the key reaches space `{}` only, and this call named `{space}`",
                row.narrowing.tenant.as_deref().unwrap_or_default()
            ));
        }
        let held = self.grants.read().expect("peer grants").1.clone();
        let granted = held.iter().any(|g| {
            !g.provider
                && g.name == row.grant
                && g.as_itself
                && grant_keys::as_itself_ops(g).any(|o| o == op)
        });
        if !granted {
            return None;
        }
        if !key.opens(op) {
            return refuse(format!(
                "`grant {}` opens it, and the key was narrowed to `{}`",
                row.grant,
                row.narrowing.ops.as_deref().unwrap_or_default().join(", ")
            ));
        }
        // Whether an op reads is the named space's version's to say, so a space
        // that has not let the key in is refused before it is asked: the
        // answer would tell a tenant on another version from no such space.
        let from = grant_keys::CALLING_SPACE;
        if home != Some(space) && !self.let_in.admits(space, &row.name, from) {
            let subject = subject_from(&key_claims(row), from);
            return Some(not_let_in(&row.name, op, from, subject));
        }
        if row.narrowing.read_only && !reads() {
            return refuse("the key is read only, and this op writes".into());
        }
        None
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
    /// grantee's grant covers `op` (owner, 2026-11-30, ask 25): a refused
    /// call leaves nothing behind. Every op call, live or not, names its op
    /// (ask 27). `None` only where no op is called: the catalog and the
    /// interface, which list every op, and a shared stream's open and
    /// removal. Those make no record, and `decide` refuses an on-behalf op
    /// until a call naming a covered one comes.
    pub async fn admit(&self, token: &str, op: Option<&str>) -> ordo_api::TokenGate {
        // An API key is proved in memory, on every call. One the door holds
        // too old a copy of may be good or not: the caller tries again.
        if grant_keys::is_key_shape(token) {
            return if self.keys_too_old() {
                ordo_api::TokenGate::Busy
            } else {
                ordo_api::TokenGate::Pass
            };
        }
        // No identity service, so no deployment's token can be verified:
        // the uniform denial at `decide`.
        let Some(keys) = &self.keys else {
            return ordo_api::TokenGate::Pass;
        };
        let now = (self.now)();
        if let Err(e) = self.refresh_grants().await {
            eprintln!(
                "peer door: the serving grants could not be read ({}): {e}",
                e.class()
            );
            return ordo_api::TokenGate::Busy;
        }
        match self.remembered(token, now) {
            // Admitted before for an op its grant did not cover: the person
            // is resolved now, if this op is covered.
            Some(Admission::Caller {
                claims,
                person: None,
            }) if claims.kind == PeerKind::OnBehalf
                && op.is_some_and(|o| self.covers(&claims.grantee, o)) =>
            {
                let Ok(settings) = &self.settings else {
                    return ordo_api::TokenGate::Pass;
                };
                return self.resolve(token, settings, claims, now).await;
            }
            Some(_) => return ordo_api::TokenGate::Pass,
            None => {}
        }
        keys.prepare(token).await;
        let settings = match &self.settings {
            Ok(s) => s,
            Err(why) => {
                // Named only to a caller the service did sign for, and
                // remembered only then: an unsigned token gets the uniform
                // denial at `decide`, as one the gate never saw.
                if keys.signature_holds(token) {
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
        let claims = match keys.verify_peer(token, &expect) {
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
        // A key's name is a key's alone: a deployment of that name would
        // answer to the key's grant.
        if grant_keys::is_key_name(&claims.grantee) {
            let a = Admission::Refused {
                decision: RecordedDecision::PeerTokenRefused,
                subject,
                why: Some(format!(
                    "grantee `{}`: a name that begins `{}` is an API key's at this \
                     deployment. Fix: register the calling deployment under another handle",
                    claims.grantee,
                    grant_keys::NAME_PREFIX
                )),
            };
            self.remember(token, claims.exp, a);
            return ordo_api::TokenGate::Pass;
        }
        if claims.chain.contains(&settings.handle) {
            let shown = claims.chain.join(" → ");
            let a = Admission::Refused {
                decision: RecordedDecision::PeerLoop,
                subject,
                why: Some(format!(
                    "grantee `{}`: this call already passed through `{}` (chain {shown} → \
                     {}), and a chain that comes back to a deployment is refused. Fix: break \
                     the cycle of grants, so no deployment calls back into one the call came \
                     through",
                    claims.grantee, settings.handle, settings.handle
                )),
            };
            self.remember(token, claims.exp, a);
            return ordo_api::TokenGate::Pass;
        }
        // As itself, or on behalf for an op no grant of this grantee
        // covers: remembered with no person, so `decide` refuses the op by
        // name and nobody is signed up for it.
        if claims.kind == PeerKind::AsItself || !op.is_some_and(|o| self.covers(&claims.grantee, o))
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

    /// Does a grant of `grantee`, on behalf of a person, cover `op`?
    fn covers(&self, grantee: &str, op: &str) -> bool {
        self.grants_of(grantee, true)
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
                    decision: RecordedDecision::GranteeNotGranted,
                    subject: subject_of(&claims, None),
                    why: Some(format!("grantee `{}`: {why}", claims.grantee)),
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
        let first = matches!(known, Ok(None));
        // A person already known who owns no space is given their tenant on
        // a later call, as every direct sign-in does: the hook answers one
        // who has it and counts nothing. The gate is in memory, so a person
        // who owns a space costs no read.
        let owns_nothing = match (&known, auth.spaces()) {
            (Ok(Some(p)), Some(lister)) => {
                !(lister.engine)()
                    .spaces_of(p)
                    .iter()
                    .any(|(_, role, status)| {
                        *role == Some(ordo_identity::Role::Owner)
                            && *status == ordo_identity::MembershipStatus::Active
                    })
            }
            (Ok(Some(_)), None) => true,
            _ => false,
        };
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
        let signed = {
            let mut dir = auth.lock_directory();
            ordo_identity::sign_in_as(
                &mut dir,
                &subject,
                sub,
                Timestamp(now),
                ordo_identity::Onboarding::ByPolicy,
            )
        };
        match signed {
            Ok(s) => {
                // The first call is also their sign-up, so it starts their
                // tenant exactly as a direct sign-in does, when
                // ORDO_PROVISION_SELF_SERVE is on (owner, 2026-12-15).
                if first || owns_nothing {
                    if let Some(signup) = auth.signup() {
                        match signup.on_sign_in(&s.principal.0, sub, now).await {
                            // A person already here is not refused their
                            // calls for want of a tenant; the next call tries
                            // again.
                            _ if !first => {}
                            crate::self_serve::Given::LimitReached => {
                                return Err(PersonRefusal::Named(format!(
                                    "the person is new here, and this deployment's tenant \
                                     sign-ups for the hour are used. Fix: try again later, or \
                                     raise {} or std.deployment.setSelfServe($signupsPerHour)",
                                    crate::self_serve::PER_HOUR_ENV
                                )));
                            }
                            crate::self_serve::Given::Failed => return Err(PersonRefusal::Busy),
                            _ => {}
                        }
                    }
                }
                Ok(s.principal)
            }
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

    /// The serving version and every grant that covers `grantee`, on
    /// behalf of a person or as itself: what `std.peer.grant` answers it
    /// (step G4).
    pub async fn grants_for(
        &self,
        grantee: &str,
    ) -> Result<(Option<String>, Vec<Expanded>), ordo_fault::StoreFault> {
        self.refresh_grants().await?;
        let version = self.grants.read().expect("peer grants").0.clone();
        Ok((version, self.grants_of(grantee, true)))
    }

    /// The grants that cover `grantee`: each `grant <name>` whose
    /// `ORDO_GRANTEE_<NAME>_CLIENT` is its id, and, on behalf of a person,
    /// `grant provider <connection>`. A live API key's name is tied to the
    /// grant it was issued under, with the ops its narrowing leaves.
    fn grants_of(&self, grantee: &str, on_behalf: bool) -> Vec<Expanded> {
        let held = self.grants.read().expect("peer grants").1.clone();
        if grant_keys::is_key_name(grantee) {
            let Some(key) = self.grant_keys.live_named(grantee, (self.now)()) else {
                return Vec::new();
            };
            return held
                .iter()
                .filter(|g| !g.provider && g.name == key.row().grant)
                .map(|g| left_by(&key, g))
                .collect();
        }
        let connection = self.settings.as_ref().ok().map(|s| s.connection.as_str());
        held.iter()
            .filter(|g| {
                if g.provider {
                    on_behalf && Some(g.name.as_str()) == connection
                } else {
                    grantee_grants::tied_client(&g.name, &*self.var)
                        .ok()
                        .flatten()
                        .is_some_and(|id| id == grantee)
                }
            })
            .cloned()
            .collect()
    }

    /// The decision on `op` in `space` for a token the gate admitted.
    /// `home` is the deployment's own space. A call as itself reaches it,
    /// and a tenant only when the tenant let the token's `from` in.
    ///
    /// It knows no op to be a read, so a read-only API key is refused every
    /// op: a door that knows calls [`PeerDoor::decide_call`].
    pub fn decide(&self, token: &str, space: &str, op: &str, home: Option<&str>) -> PeerDecision {
        self.decide_call(token, space, op, home, || false)
    }

    /// [`PeerDoor::decide`], with `reads` saying whether the op only reads,
    /// as the version serving `space` declares it. An API key is proved once
    /// here, and its narrowing and its grant are both asked of that one key.
    pub fn decide_call(
        &self,
        token: &str,
        space: &str,
        op: &str,
        home: Option<&str>,
        reads: impl FnOnce() -> bool,
    ) -> PeerDecision {
        let now = (self.now)();
        let admission = if grant_keys::is_key_shape(token) {
            let Some(key) = self.proved(token) else {
                return PeerDecision::Unknown;
            };
            let admission = self.by_key(&key, now);
            if matches!(admission, Admission::Caller { .. }) {
                if let Some(refused) = self.outside_its_narrowing(&key, space, op, home, reads) {
                    return refused;
                }
            }
            Some(admission)
        } else {
            self.remembered(token, now)
        };
        self.decide_admitted(admission, space, op, home)
    }

    /// The decision for a caller whichever proof admitted it.
    fn decide_admitted(
        &self,
        admission: Option<Admission>,
        space: &str,
        op: &str,
        home: Option<&str>,
    ) -> PeerDecision {
        let (claims, person) = match admission {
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
        let grantee = claims.grantee.clone();
        let refuse = |why: String| PeerDecision::Refused {
            decision: RecordedDecision::GranteeNotGranted,
            subject: subject.clone(),
            why: Some(format!("grantee `{grantee}`, op `{op}`: {why}")),
        };
        let on_behalf = claims.kind == PeerKind::OnBehalf;
        // What the grantee's apply asks (step G4): its own grant, and the
        // ops it calls. Any grantee a grant covers, as itself, in the
        // deployment's own space.
        if crate::peer_ops::GRANTEE_OPS.contains(&op) && !self.grants_of(&grantee, true).is_empty()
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
                grantee: grantee.clone(),
                subject: subject.clone(),
            };
        }
        let grants = self.grants_of(&grantee, on_behalf);
        if grants.is_empty() {
            let names = self.grant_names();
            return refuse(format!(
                "`{grantee}` is not a grantee of this deployment: no grant is tied to it{}. \
                 Fix: set ORDO_GRANTEE_<NAME>_CLIENT={grantee} for the grant it should use{}",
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
                // Letting a calling space in comes with a grant marked
                // `as itself`, the grant whose calls the list admits
                // (`grantee_grants::WITH_AS_ITSELF`, owner 2026-12-24, ask
                // 13). In a grant for a person only, naming it opens
                // nothing.
                if op == grantee_grants::SET_GRANTEE
                    && !grants
                        .iter()
                        .any(|g| g.as_itself && g.ops.iter().any(|o| o == op))
                {
                    return refuse(match grants.iter().find(|g| g.as_itself) {
                        Some(g) => format!(
                            "`{}` was applied before `{op}` came with `as itself`, so this \
                             grantee's calling spaces cannot be let in yet. Fix: apply this \
                             deployment's file again",
                            g.header()
                        ),
                        None => format!(
                            "no grant marked `as itself` lets this grantee's calling spaces be \
                             let in. Fix: mark the grant `as itself` (`grant <name> as itself \
                             {{ … }}`) in this deployment's file, and apply: `{op}` comes with it"
                        ),
                    });
                }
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
                    grantee,
                    subject,
                }
            }
            PeerKind::AsItself => {
                // It acts for the person a call is made for, and a call
                // as itself is made for nobody: as itself, no calling space
                // can let itself in.
                if grantee_grants::GRANTABLE_PLATFORM_OPS.contains(&op) {
                    return refuse(
                        "this op acts for the person a call is made for, and a call as itself \
                         is made for nobody. Fix: call it on behalf of a signed-in person"
                            .into(),
                    );
                }
                if !grants
                    .iter()
                    .any(|g| g.as_itself && g.ops.iter().any(|o| o == op))
                {
                    return refuse(unreachable_as_itself(&grants, op));
                }
                if home == Some(space) {
                    return PeerDecision::AsItself { grantee, subject };
                }
                // A tenant: only one that let the calling space in (I3).
                let Some(from) = claims.from.clone() else {
                    return refuse(format!(
                        "a call as itself reaches a tenant only from a calling space the \
                         tenant let in, and this token names none: the identity service \
                         wrote no `from` into it. Fix: upgrade the identity service, or call \
                         in this deployment's own space{}",
                        home.map(|h| format!(" `{h}`")).unwrap_or_default()
                    ));
                };
                let subject = subject_from(&claims, &from);
                if !self.let_in.admits(space, &grantee, &from) {
                    return not_let_in(&grantee, op, &from, subject);
                }
                PeerDecision::LetIn {
                    grantee,
                    from,
                    subject,
                }
            }
        }
    }

    /// The chain of a token the gate admitted: the deployments the call
    /// passed through, oldest first, the grantee last. Every peer call the
    /// op makes passes it on (step G5b), so a cycle comes back here, or to
    /// any deployment on it, and is refused as a loop at once.
    pub fn chain_of(&self, token: &str) -> Vec<String> {
        match self.remembered(token, (self.now)()) {
            Some(Admission::Caller { claims, .. }) => claims.chain,
            _ => Vec::new(),
        }
    }

    /// The calling space of a token the gate admitted: its `from` claim,
    /// which the identity service wrote under its signature (I1). `None`
    /// for a token with none, or one the gate did not admit. Read by
    /// `std.space.setGrantee`, so a person lets in only the space they call
    /// from.
    pub fn from_of(&self, token: &str) -> Option<String> {
        match self.remembered(token, (self.now)()) {
            Some(Admission::Caller { claims, .. }) => claims.from,
            _ => None,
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
            .map(|g| grantee_grants::client_env(&g.name))
            .collect();
        names.into_iter().collect()
    }
}

/// What an API key's proof says of its caller: the key, as itself. It came
/// through no deployment, so its chain is empty and the next deployment sees
/// this one first.
fn key_claims(row: &KeyRow) -> PeerClaims {
    PeerClaims {
        iss: String::new(),
        aud: String::new(),
        sub: row.name.clone(),
        grantee: row.name.clone(),
        kind: PeerKind::AsItself,
        chain: Vec::new(),
        from: Some(grant_keys::CALLING_SPACE.to_string()),
        iat: row.created_at,
        exp: row.expires_at.unwrap_or(u64::MAX),
        jti: row.id.clone(),
    }
}

/// `grant` with the ops `key`'s narrowing leaves it. The platform ops a
/// grant may name act for a person, so no key has them.
fn left_by(key: &HeldKey, grant: &Expanded) -> Expanded {
    let mut left = grant.clone();
    left.ops = grant_keys::as_itself_ops(grant)
        .filter(|op| key.opens(op))
        .cloned()
        .collect();
    left
}

/// The refusal of an API key calling an op that asks for a reauth, unless
/// `ORDO_GRANT_KEYS_PASS_REAUTH` is on.
pub fn key_needs_reauth(key: &str, op: &str, subject: Subject) -> PeerDecision {
    let setting = grant_keys::PASS_REAUTH_ENV;
    PeerDecision::Refused {
        decision: RecordedDecision::StepUpRequired,
        subject,
        why: Some(format!(
            "API key `{key}`, op `{op}`: this deployment asks for a reauth for this op, and a \
             key has no person to reauth. Fix: a signed-in person calls it; or the deployment \
             owner sets {setting}=on, which lets every key call the ops its grant names that \
             ask for one"
        )),
    }
}

/// Why a grantee's call as itself is refused: no grant it holds is marked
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
            "no grant marked `as itself` opens it to the grantee. Fix: add the line `{op}` to \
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

/// The principal and agent a grantee calling is recorded under:
/// `grantee:<handle>`. Rows written before "consumer" became "grantee"
/// (owner, 2026-12-12) say `consumer:<handle>` and stay as written.
pub fn agent(grantee: &str) -> String {
    format!("grantee:{grantee}")
}

/// The grantee an [`agent`] names, the earlier `consumer:` form included.
pub fn grantee_of(caller: &str) -> Option<&str> {
    caller
        .strip_prefix("grantee:")
        .or_else(|| caller.strip_prefix("consumer:"))
}

/// The record's subject for a call as itself into a tenant: the grantee,
/// with the calling space it came from (I3).
fn subject_from(claims: &PeerClaims, from: &str) -> Subject {
    let mut subject = subject_of(claims, None);
    if let Subject::Attributed { token: Some(t), .. } = &mut subject {
        t.from = Some(from.to_string());
    }
    subject
}

/// The record's subject: the person (their principal here when known) or
/// the grantee, with the grantee and the token's id beside it.
fn subject_of(claims: &PeerClaims, person: Option<&PrincipalId>) -> Subject {
    let (who, kind) = match claims.kind {
        PeerKind::OnBehalf => (
            person
                .map(|p| p.0.clone())
                .unwrap_or_else(|| claims.sub.clone()),
            "peer-person",
        ),
        PeerKind::AsItself if grant_keys::is_key_name(&claims.grantee) => {
            (agent(&claims.grantee), "peer-key")
        }
        PeerKind::AsItself => (agent(&claims.grantee), "peer-client"),
    };
    Subject::deployment(
        &who,
        TokenFacts {
            kind: kind.to_string(),
            client: claims.grantee.clone(),
            sid: claims.jti.clone(),
            from: None,
        },
    )
}
