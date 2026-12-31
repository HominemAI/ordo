//! Built-in provisioning on sign-up: the op that sets it, what the
//! environment seeds at boot, and the hook that gives a person a tenant
//! (`plan-provisioning-on-signup.md` P2 and P3). The setting, its store
//! and the limits' words are in sign-in (`ordo_signin::self_serve`); the
//! facade `crate::self_serve` names both halves at one path.

use ordo_identity::StoreFault;
use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_exec::sql_lit;
use ordo_signin::self_serve::{
    Counted, Given, Limit, SelfServe, SelfServeStore, Setting, MODE_ENV, MODE_KEY, PER_HOUR_ENV,
    PER_HOUR_KEY, SET_SELF_SERVE, STUCK_REASON,
};
use serde_json::json;

use crate::tenant_ops::{OwnTenant, TenantOps};

/// The window the limits count over.
const WINDOW_SECS: u64 = 3600;

/// What the environment says at boot. `None` seeds nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfServeConfig {
    pub mode: Option<SelfServe>,
    pub per_hour: Option<Limit>,
    /// The intervals and caps of setting up an own tenant (owner,
    /// 2026-10-21), read here so a bad value refuses the boot.
    pub setup: crate::tenant_setup::SetupSettings,
}

impl SelfServeConfig {
    /// Read the two variables. A value that does not parse refuses the
    /// boot and names its variable.
    pub fn from_env() -> Result<SelfServeConfig, (&'static str, String)> {
        let read = |var: &'static str| match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => Some(v),
            _ => None,
        };
        Ok(SelfServeConfig {
            mode: read(MODE_ENV)
                .map(|v| SelfServe::parse(&v))
                .transpose()
                .map_err(|e| (MODE_ENV, e))?,
            per_hour: read(PER_HOUR_ENV)
                .map(|v| Limit::parse(&v))
                .transpose()
                .map_err(|e| (PER_HOUR_ENV, e))?,
            setup: crate::tenant_setup::SetupSettings::from_env()?,
        })
    }
}

/// What a boot does with the environment: each variable seeds its
/// setting only when nothing is stored, and a variable that disagrees
/// with what is stored is named and does not win. Returns the notes to
/// print.
pub async fn boot(
    store: &SelfServeStore,
    env: &SelfServeConfig,
    at: u64,
) -> Result<Vec<String>, StoreFault> {
    let mut notes = Vec::new();
    let items: [(&str, &str, Option<String>); 2] = [
        (MODE_KEY, MODE_ENV, env.mode.map(|m| m.word().to_string())),
        (PER_HOUR_KEY, PER_HOUR_ENV, env.per_hour.map(Limit::word)),
    ];
    for (key, var, wanted) in items {
        let Some(wanted) = wanted else { continue };
        match store.stored(key).await? {
            None => store.put(key, &wanted, "environment", at).await?,
            Some(now) if now != wanted => notes.push(format!(
                "{var} disagrees with the stored setting, which is `{now}` and wins; change \
                 it with {SET_SELF_SERVE}"
            )),
            Some(_) => {}
        }
    }
    Ok(notes)
}

/// What the ops of this module need: the store and the deployment's own
/// space, the only one the setting answers in.
pub struct SelfServeOps {
    pub store: SelfServeStore,
    pub home: String,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
}

impl SelfServeOps {
    /// `std.deployment.setSelfServe($mode?, $signupsPerHour?)`. With none of them it answers the settings and
    /// changes nothing.
    pub async fn execute(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "self-serve provisioning is the deployment's setting and this op answers only \
                 in the deployment's own space",
            ));
        }
        let text = |n: &str| {
            bound
                .0
                .get(n)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let refuse = |e: String| ExecError::new(ErrorCode::TenantRefused, e);
        let mode = text("mode")
            .map(SelfServe::parse)
            .transpose()
            .map_err(refuse)?;
        let per_hour = text("signupsPerHour")
            .map(Limit::parse)
            .transpose()
            .map_err(refuse)?;
        let now = (self.now)();
        let changed = mode.is_some() || per_hour.is_some();
        let s = self
            .store
            .set(mode, per_hour, caller, now)
            .await
            .map_err(ExecError::from)?;
        if changed {
            if let Some(stream) = &self.stream {
                crate::enrolment::record(
                    stream,
                    &crate::enrolment::Act {
                        act: "self-serve-set",
                        detail: format!(
                            "mode={} signups_per_hour={}",
                            s.mode.word(),
                            s.per_hour.word()
                        ),
                        by: Some(caller),
                        tenant: Some(space),
                        deployment: true,
                        at: now,
                    },
                );
            }
        }
        Ok(ExecResult {
            position: None,
            rows: vec![json!({
                "mode": s.mode.word(),
                "signupsPerHour": s.per_hour.word(),
            })],
            next_cursor: None,
        })
    }
}

/// A store error as the sign-up limit's refusal.
fn unavailable(e: impl crate::auth::store_failure::IntoFault) -> Refusal {
    Refusal::Unavailable(crate::auth::StoreFailure::from(e))
}

/// Why a sign-up was not counted in.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The deployment-wide limit is reached.
    DeploymentFull,
    /// The settings or the count could not be read, and whether that was a
    /// full pool (`crate::auth::StoreFailure`).
    Unavailable(crate::auth::StoreFailure),
}

/// The hook's state, set once on the authentication state.
pub struct Signup {
    pub store: SelfServeStore,
    pub tenants: Arc<TenantOps>,
    /// Serialises check-then-count in this process.
    gate: tokio::sync::Mutex<()>,
}

impl Signup {
    pub fn new(store: SelfServeStore, tenants: Arc<TenantOps>) -> Signup {
        Signup {
            store,
            tenants,
            gate: tokio::sync::Mutex::new(()),
        }
    }

    /// The settings in force, or `None` when they cannot be read.
    pub async fn setting(&self) -> Option<Setting> {
        self.store.get().await.ok()
    }

    /// Count one sign-up or provision in, or refuse it. Answers `Ok` without
    /// counting when the setting is `off`.
    pub async fn admit(&self, what: Counted, now: u64) -> Result<(), Refusal> {
        let s = self.store.get().await.map_err(unavailable)?;
        if s.mode == SelfServe::Off {
            return Ok(());
        }
        self.count(what, now, &s).await
    }

    /// Count one new guest in, or refuse it, **whatever the mode**. The
    /// ceiling is the only bound on guest creation, since no limit reads a
    /// visitor's address (`plan-auth-federated.md` §7A), so it holds under
    /// `off` too. A guest is a sign-up, counted with the registrations.
    pub async fn admit_guest(&self, now: u64) -> Result<(), Refusal> {
        let s = self.store.get().await.map_err(unavailable)?;
        self.count(Counted::Registration, now, &s).await
    }

    async fn count(&self, what: Counted, now: u64, s: &Setting) -> Result<(), Refusal> {
        let pool = &self.store.pool;
        let kind = sql_lit(what.kind());
        let since = now.saturating_sub(WINDOW_SECS);
        let _one_at_a_time = self.gate.lock().await;
        pool.rows(&format!(r#"DELETE FROM "$signup" WHERE "at" <= {since}"#))
            .await
            .map_err(unavailable)?;
        let rows = pool
            .rows(&format!(
                r#"SELECT count(*) FROM "$signup" WHERE "kind" = {kind} AND "at" > {since}"#
            ))
            .await
            .map_err(unavailable)?;
        let total = rows
            .first()
            .and_then(|r| r.first())
            .and_then(|c| c.as_deref())
            .and_then(|c| c.parse::<u64>().ok())
            .unwrap_or(0);
        if !s.per_hour.allows(total) {
            return Err(Refusal::DeploymentFull);
        }
        pool.rows(&format!(
            r#"INSERT INTO "$signup" ("at", "kind") VALUES ({now}, {kind})"#
        ))
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    /// The hook of `/auth/complete` (§2.3): give a person who signed in a
    /// tenant of their own, when the setting says so.
    ///
    /// Which sign-in method was used has no bearing (owner, 2026-10-08). The
    /// sign-in has succeeded whatever this answers: the identity is real
    /// whatever became of its tenant.
    pub async fn on_sign_in(&self, principal: &str, display: &str, now: u64) -> Given {
        let Ok(s) = self.store.get().await else {
            return Given::Failed;
        };
        if s.mode == SelfServe::Off {
            return Given::Nothing;
        }
        // A person who already has a tenant is answered with it and is not
        // counted: the limits protect the cost of making one.
        match crate::tenants::own_of(&self.store.pool, principal).await {
            Ok(Some(t)) => {
                return match t.state {
                    // A paused own tenant is still theirs (27ar).
                    crate::tenants::State::Active | crate::tenants::State::Paused => {
                        Given::Space(t.id)
                    }
                    _ => Given::InProgress,
                };
            }
            Ok(None) => {}
            Err(_) => return Given::Failed,
        }
        match self.count(Counted::Provision, now, &s).await {
            Ok(()) => {}
            Err(Refusal::Unavailable(_)) => return Given::Failed,
            Err(_) => return Given::LimitReached,
        }
        match self.tenants.start_own(principal, display).await {
            Ok(OwnTenant::Created { space, .. }) | Ok(OwnTenant::Existing { space }) => {
                Given::Space(space)
            }
            Ok(OwnTenant::InProgress { .. }) => Given::InProgress,
            Err(_) => Given::Failed,
        }
    }

    /// Where the person's own tenant stands. `serves` says whether the door
    /// on this replica serves the person in a space, which is what `ready`
    /// waits for: a tenant that is `active` and not yet in this replica's
    /// door would refuse the person's first call.
    pub async fn status(&self, principal: &str, serves: impl Fn(&str) -> bool) -> OwnStatus {
        let Ok(s) = self.store.get().await else {
            return OwnStatus::Unreadable;
        };
        let Ok(found) = crate::tenants::latest_own(&self.store.pool, principal).await else {
            return OwnStatus::Unreadable;
        };
        use crate::tenants::State;
        match found {
            None if s.mode == SelfServe::Off => OwnStatus::Off,
            None => OwnStatus::None,
            Some(t) => match t.state {
                State::Active | State::Paused if serves(&t.id) => OwnStatus::Ready { space: t.id },
                State::Active | State::Paused => OwnStatus::Provisioning {
                    space: t.id,
                    step: "serving",
                    stuck: false,
                    attempts: 0,
                },
                State::Provisioning => {
                    // Stuck by the same clock the sweep reads, so the person
                    // hears it as soon as the deployment owner does.
                    let now = crate::runtime::now_secs();
                    let after = self.tenants.setup().stuck_secs;
                    OwnStatus::Provisioning {
                        step: t.phase.as_str(),
                        stuck: t.stuck_at > 0 || now.saturating_sub(t.created_at) >= after,
                        attempts: t.attempts,
                        space: t.id,
                    }
                }
                // Deleted by its owner: the person has no tenant of their
                // own now, and the latch no longer holds it, so a sign-in
                // makes a new one as for a person who never had one.
                State::Deleted if s.mode == SelfServe::Off => OwnStatus::Off,
                State::Deleted => OwnStatus::None,
                State::Failed | State::Reaped => OwnStatus::Failed {
                    reason: failed_reason(t.phase),
                    space: t.id,
                },
            },
        }
    }

    /// `POST /auth/provisioning`: start the person's tenant again after a
    /// failure, or for the first time. A tenant already made or being made
    /// is left alone. Counted against the hour's provisions like a sign-in.
    pub async fn retry(&self, principal: &str, now: u64) -> Given {
        let name = match crate::tenants::latest_own(&self.store.pool, principal).await {
            Ok(Some(t)) => t.name,
            _ => String::new(),
        };
        self.on_sign_in(principal, &name, now).await
    }
}

/// Where a person's own tenant stands (`GET /auth/provisioning`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnStatus {
    /// Self-serve provisioning is `off` and the person has none.
    Off,
    /// The setting is on and the person has none yet: a sign-in, or a
    /// `POST /auth/provisioning`, starts one.
    None,
    /// Being made. `step` is the registry's phase, or `serving` for a tenant
    /// made and not yet in this replica's door. `stuck` once it has taken
    /// longer than `ORDO_PROVISION_STUCK_SECS`; it is still being tried.
    /// `attempts` is how many tries failed.
    Provisioning {
        space: String,
        step: &'static str,
        stuck: bool,
        attempts: u64,
    },
    /// Made, and this replica's door serves the person in it.
    Ready { space: String },
    /// It stopped. `reason` is said to the person; the registry's own note,
    /// which can name hosts, is only for the deployment owner.
    Failed { space: String, reason: String },
    /// The settings or the registry could not be read.
    Unreadable,
}

impl OwnStatus {
    /// The answer of `GET /auth/provisioning`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            OwnStatus::Off => json!({"state": "off", "setting": MODE_ENV}),
            OwnStatus::None => json!({"state": "none"}),
            OwnStatus::Provisioning {
                space,
                step,
                stuck: false,
                attempts,
            } => {
                json!({"state": "provisioning", "space": space, "step": step, "stuck": false,
                       "attempts": attempts})
            }
            // Stuck is said to the person in words, and names the setting
            // that decides when, for the app developer reading the answer.
            OwnStatus::Provisioning {
                space,
                step,
                stuck: true,
                attempts,
            } => json!({
                "state": "provisioning",
                "space": space,
                "step": step,
                "stuck": true,
                "attempts": attempts,
                "reason": STUCK_REASON,
                "setting": crate::tenant_setup::STUCK_ENV,
            }),
            OwnStatus::Ready { space } => json!({"state": "ready", "space": space}),
            OwnStatus::Failed { space, reason } => {
                json!({"state": "failed", "space": space, "reason": reason})
            }
            OwnStatus::Unreadable => json!({"state": "unavailable"}),
        }
    }
}

/// What a person is told about a provision that stopped, by how far it got.
fn failed_reason(phase: crate::tenants::Phase) -> String {
    use crate::tenants::Phase;
    // A phase names work done, so the step that stopped is the next one.
    let at = match phase {
        Phase::Reserved => "before anything was made",
        Phase::Targeted => "while its keys were being made",
        Phase::Custody => "while its database was being made",
        Phase::Database => "while its database was being connected",
        Phase::Attached => "while you were being added as its owner",
        Phase::Founded => "just before it opened",
    };
    format!(
        "setting up your account stopped {at}. Nothing you did caused it. Try again, and tell \
         the deployment owner if it keeps happening"
    )
}

/// `std.deployment.setSelfServe` (`plan-provisioning-on-signup.md` P2). Every
/// parameter is optional text: a mode word, and two limits that are a number
/// or `unlimited`.
pub fn specs() -> Vec<OpSpec> {
    let text = |name: &str, max: u32| ParamSpec {
        name: name.to_string(),
        ty: ParamTy::Text { max_len: Some(max) },
        required: false,
        bounds: None,
    };
    vec![OpSpec {
        name: SET_SELF_SERVE.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![text("mode", 16), text("signupsPerHour", 16)],
        output_fields: ["mode", "signupsPerHour"]
            .iter()
            .map(|f| FieldSpec::new(*f))
            .collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NotARead),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}
