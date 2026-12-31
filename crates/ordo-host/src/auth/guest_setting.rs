//! Guest sign-in's setting: what the environment says, the stored value
//! over `$deploymentsetting`, the op that changes it, and where
//! `/auth/complete` reads it from ([`super::guest`] is the method and its
//! routes).
//!
//! A leaf of `auth`: it names no route, so the state that holds it does not
//! reach one.

use std::sync::Arc;

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_exec::{sql_lit, Pool};
use ordo_identity::StoreFault;
use ordo_signin::store_failure::IntoFault;
use serde_json::json;

/// The setting that turns guest sign-in on.
pub const SETTING: &str = "ORDO_AUTH_GUEST";
/// How long an unclaimed guest no tenant admitted is kept.
pub const TTL_SETTING: &str = "ORDO_AUTH_GUEST_TTL_SECS";
/// The op that changes the stored setting.
pub const SET_GUEST: &str = "std.deployment.setGuest";

pub(crate) const KEY: &str = "auth_guest";

/// Whether a new guest may be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuestMode {
    #[default]
    Off,
    On,
}

impl GuestMode {
    pub fn word(self) -> &'static str {
        match self {
            GuestMode::Off => "off",
            GuestMode::On => "on",
        }
    }

    /// The one on/off reader's spellings (`ordo_env::switch`, AGENTS.md
    /// rule 9), for the variable and the op alike.
    pub fn parse(s: &str) -> Result<GuestMode, String> {
        match ordo_env::parse_switch(s) {
            Some(true) => Ok(GuestMode::On),
            Some(false) => Ok(GuestMode::Off),
            None => ordo_env::switch_from(Some(s), false)
                .and(Err(format!("`{}` is not on or off", s.trim()))),
        }
    }
}

/// What the environment says at boot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuestConfig {
    /// `ORDO_AUTH_GUEST`. `None` seeds nothing.
    pub seed: Option<GuestMode>,
    /// `ORDO_AUTH_GUEST_TTL_SECS`. `None` is the registration lifetime.
    pub ttl_secs: Option<u64>,
}

impl GuestConfig {
    /// Read the two variables. A refusal names the variable.
    pub fn from_vars(
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<GuestConfig, (&'static str, String)> {
        let set = |k: &str| env(k).filter(|v| !v.trim().is_empty());
        let seed = set(SETTING)
            .map(|v| GuestMode::parse(&v))
            .transpose()
            .map_err(|e| (SETTING, e))?;
        let ttl_secs = match set(TTL_SETTING) {
            None => None,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    return Err((
                        TTL_SETTING,
                        format!(
                            "`{raw}` is not a number of seconds above zero; unset it to keep \
                             guests as long as any registration"
                        ),
                    ))
                }
            },
        };
        Ok(GuestConfig { seed, ttl_secs })
    }
}

/// The stored setting, over `$deploymentsetting`.
#[derive(Clone)]
pub struct GuestStore {
    pool: Pool,
}

impl GuestStore {
    pub fn new(pool: Pool) -> GuestStore {
        GuestStore { pool }
    }

    /// Make the settings table if it is missing.
    pub async fn ensure_table(&self) -> Result<(), StoreFault> {
        self.pool
            .rows(crate::admission::SETTING_DDL)
            .await
            .map(|_| ())
            .map_err(IntoFault::fault)
    }

    /// The setting in force. A stored value that no longer parses reads as
    /// `off`, the safe direction.
    pub async fn get(&self) -> Result<GuestMode, StoreFault> {
        Ok(self
            .stored()
            .await?
            .map(|v| GuestMode::parse(&v).unwrap_or_default())
            .unwrap_or_default())
    }

    async fn stored(&self) -> Result<Option<String>, StoreFault> {
        let rows = self
            .pool
            .rows(&format!(
                r#"SELECT "value" FROM "$deploymentsetting" WHERE "key" = {}"#,
                sql_lit(KEY)
            ))
            .await
            .map_err(|e| {
                ordo_signin::store_failure::pool_fault(e, "the guest setting could not be read")
            })?;
        Ok(rows.first().and_then(|r| r[0].clone()))
    }

    /// Write the setting.
    pub async fn set(&self, mode: GuestMode, by: &str, at: u64) -> Result<(), StoreFault> {
        self.pool
            .rows(&format!(
                r#"INSERT INTO "$deploymentsetting" ("key", "value", "updated_by", "updated_at")
                   VALUES ({}, {}, {}, {at})
                   ON CONFLICT ("key") DO UPDATE SET "value" = EXCLUDED."value",
                     "updated_by" = EXCLUDED."updated_by", "updated_at" = EXCLUDED."updated_at""#,
                sql_lit(KEY),
                sql_lit(mode.word()),
                sql_lit(by),
            ))
            .await
            .map(|_| ())
            .map_err(|e| {
                ordo_signin::store_failure::pool_fault(e, "the guest setting could not be written")
            })
    }

    /// What a boot does with the environment: seed when nothing is stored,
    /// and name a disagreement, which loses. Returns the lines to print.
    pub async fn boot(&self, env: &GuestConfig, at: u64) -> Result<Vec<String>, StoreFault> {
        self.ensure_table().await?;
        let Some(wanted) = env.seed else {
            return Ok(Vec::new());
        };
        match self.stored().await? {
            None => {
                self.set(wanted, "environment", at).await?;
                Ok(Vec::new())
            }
            Some(now) if now != wanted.word() => Ok(vec![format!(
                "{SETTING} disagrees with the stored setting, which is `{now}` and wins; change \
                 it with {SET_GUEST}"
            )]),
            Some(_) => Ok(Vec::new()),
        }
    }
}

/// Where `/auth/complete` reads the setting from.
pub struct Guests {
    source: Source,
}

enum Source {
    Fixed(GuestMode),
    Stored(GuestStore),
}

impl Guests {
    /// A setting that does not change: a test, or an assembly with no store.
    pub fn fixed(mode: GuestMode) -> Guests {
        Guests {
            source: Source::Fixed(mode),
        }
    }

    /// The stored setting, read at each new guest.
    pub fn stored(store: GuestStore) -> Guests {
        Guests {
            source: Source::Stored(store),
        }
    }

    /// The setting in force.
    pub async fn mode(&self) -> Result<GuestMode, StoreFault> {
        match &self.source {
            Source::Fixed(m) => Ok(*m),
            Source::Stored(s) => s.get().await,
        }
    }
}

/// The ops' state: the store and the deployment's own space, the only one
/// the setting answers in.
pub struct GuestOps {
    pub store: GuestStore,
    pub home: String,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
}

impl GuestOps {
    /// `std.deployment.setGuest($mode?)`. Without `mode` it answers the
    /// setting and changes nothing.
    pub async fn execute(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        if space != self.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "guest sign-in is the deployment's setting and this op answers only in the \
                 deployment's own space",
            ));
        }
        let mode = bound
            .0
            .get("mode")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(GuestMode::parse)
            .transpose()
            .map_err(|e| ExecError::new(ErrorCode::TenantRefused, e))?;
        let now = (self.now)();
        let unavailable = |e: StoreFault| ExecError::from(e);
        if let Some(m) = mode {
            self.store.set(m, caller, now).await.map_err(unavailable)?;
            if let Some(stream) = &self.stream {
                crate::enrolment::record(
                    stream,
                    &crate::enrolment::Act {
                        act: "guest-set",
                        detail: format!("mode={}", m.word()),
                        by: Some(caller),
                        tenant: Some(space),
                        deployment: true,
                        at: now,
                    },
                );
            }
        }
        let m = self.store.get().await.map_err(unavailable)?;
        Ok(ExecResult {
            position: None,
            rows: vec![json!({"mode": m.word()})],
            next_cursor: None,
        })
    }
}

/// `std.deployment.setGuest` (`plan-auth-federated.md` §7A): one optional
/// text parameter, `on` or `off`.
pub fn specs() -> Vec<OpSpec> {
    vec![OpSpec {
        name: SET_GUEST.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind: OpKind::Write,
        params: vec![ParamSpec {
            name: "mode".to_string(),
            ty: ParamTy::Text { max_len: Some(8) },
            required: false,
            bounds: None,
        }],
        output_fields: vec![FieldSpec::new("mode")],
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
