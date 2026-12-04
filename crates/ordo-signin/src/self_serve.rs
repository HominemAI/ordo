//! Built-in provisioning on sign-up: the setting, the two limits and the
//! hook (`plan-provisioning-on-signup.md` P2 and P3).
//!
//! # One setting, three layers
//!
//! `ORDO_PROVISION_SELF_SERVE` is `off` (the default) or `on-signup`. It is
//! stored in `$deploymentsetting` (the pattern guest sign-in shares): the
//! environment **seeds** it on a boot that finds nothing stored, the op
//! `std.deployment.setSelfServe` writes it, and after that the stored value
//! wins, so a change an app developer made through the op is not undone by
//! the next restart. The console will call the op.
//!
//! The limit follows the owner's principle (*"we do not enforce an app
//! developer's choices but we can have it as default"*): it is a
//! deployment default the app developer can change, never a fixed system
//! value.
//!
//! | Setting | Default | Environment | Op parameter |
//! |---|---|---|---|
//! | self-serve | `off` | `ORDO_PROVISION_SELF_SERVE` | `mode` |
//! | sign-ups an hour, whole deployment | 60 | `ORDO_PROVISION_SIGNUPS_PER_HOUR` | `signupsPerHour` |
//!
//! Self-serve provisioning does not depend on which sign-in method was used,
//! and does not read the platform-op presence list (owner, 2026-10-08).
//!
//! A limit is a whole number or the word `unlimited`. The default (60) is the
//! owner's, 2026-09-29.
//!
//! No limit here decides on a visitor's address, because behind a proxy the
//! socket shows the proxy's (owner, 2026-10-06). The per-address sign-up
//! limit, `ORDO_PROVISION_SIGNUPS_PER_ADDRESS_PER_HOUR`, is proxy mode's
//! (`proxy`): off by default, read only in proxy mode, and a
//! slow-down, never a refusal.
//!
//! # What the limits count
//!
//! Only while the setting is `on-signup`. Under `off` nothing here runs.
//!
//! - A **registration** without a ticket (`POST /auth/register`) is one
//!   sign-up. It is counted before the ceremony begins, so a refused sign-up
//!   mints nothing. A registration that presents a ticket is an invitation
//!   somebody in a tenant made, and is not counted.
//! - A **provision** (the hook giving a person a tenant, which costs a
//!   database) is counted separately, with the same limit.
//!
//! Both are a sliding hour, kept as rows in `$signup` (so every replica
//! counts the same rows) and checked under a lock in this process. Two
//! replicas checking at the same instant can each let one more through, so
//! the limit is exact per replica and over by at most the replica count.
//!
//! # The hook
//!
//! `Signup::on_sign_in` runs after `/auth/complete` has minted its token
//! and touches nothing before that. It runs on every sign-in under
//! `on-signup`, which is what makes a failed provision retryable and gives a
//! tenant to a person who registered before the setting was turned on.
//!
//! **It does not wait for the tenant** (owner, 2026-10-21: *"The process of
//! provisioning should not be a waiting call."*). It writes the tenant's
//! registry row and answers `provisioning: "in progress"`; the tenant is made
//! on a task of its own (`TenantOps::start_own`). The person's page reads
//! `Signup::status` through `GET /auth/provisioning` until it says
//! `ready`, and `POST /auth/provisioning` starts again after a failure.

use ordo_identity::StoreFault;

use ordo_exec::{sql_lit, Pool};
use serde_json::json;

pub const SET_SELF_SERVE: &str = "std.deployment.setSelfServe";

/// Every op of this module, for registration.
pub const OPS: [&str; 1] = [SET_SELF_SERVE];

pub const MODE_ENV: &str = "ORDO_PROVISION_SELF_SERVE";
pub const PER_HOUR_ENV: &str = "ORDO_PROVISION_SIGNUPS_PER_HOUR";

pub const MODE_KEY: &str = "provision_self_serve";
pub const PER_HOUR_KEY: &str = "provision_signups_per_hour";

/// The owner's defaults, 2026-09-29. A default, not a ceiling.
pub const DEFAULT_SIGNUPS_PER_HOUR: u64 = 60;

/// `$signup`: one row per counted sign-up or provision.
pub const SIGNUP_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$signup" (
  "at"   bigint NOT NULL,
  "kind" text   NOT NULL
)"#;
const SIGNUP_INDEX: &str =
    r#"CREATE INDEX IF NOT EXISTS "$signup_kind_at" ON "$signup" ("kind", "at")"#;

/// Whether a person who signs in is given a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelfServe {
    #[default]
    Off,
    OnSignup,
}

impl SelfServe {
    pub fn word(self) -> &'static str {
        match self {
            SelfServe::Off => "off",
            SelfServe::OnSignup => "on-signup",
        }
    }

    pub fn parse(s: &str) -> Result<SelfServe, String> {
        match s.trim() {
            "off" => Ok(SelfServe::Off),
            "on-signup" => Ok(SelfServe::OnSignup),
            other => Err(format!(
                "`{other}` is not `off` or `on-signup`, the two values self-serve provisioning \
                 takes"
            )),
        }
    }
}

/// A sign-up limit: a count an hour, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    PerHour(u64),
    Unlimited,
}

impl Limit {
    pub fn word(self) -> String {
        match self {
            Limit::PerHour(n) => n.to_string(),
            Limit::Unlimited => "unlimited".to_string(),
        }
    }

    pub fn parse(s: &str) -> Result<Limit, String> {
        let s = s.trim();
        if s == "unlimited" {
            return Ok(Limit::Unlimited);
        }
        match s.parse::<u64>() {
            Ok(n) if n > 0 => Ok(Limit::PerHour(n)),
            _ => Err(format!(
                "`{s}` is not a positive whole number or `unlimited`"
            )),
        }
    }

    pub fn allows(self, used: u64) -> bool {
        match self {
            Limit::PerHour(n) => used < n,
            Limit::Unlimited => true,
        }
    }
}

/// The settings in force: what is stored, else the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub mode: SelfServe,
    pub per_hour: Limit,
}

impl Default for Setting {
    fn default() -> Setting {
        Setting {
            mode: SelfServe::Off,
            per_hour: Limit::PerHour(DEFAULT_SIGNUPS_PER_HOUR),
        }
    }
}

pub async fn ensure_table(pool: &Pool) -> Result<(), ordo_exec::PoolError> {
    for ddl in [crate::admission::SETTING_DDL, SIGNUP_DDL, SIGNUP_INDEX] {
        if pool.rows(ddl).await.is_err() {
            pool.rows(ddl).await?;
        }
    }
    Ok(())
}

/// The stored settings, over `$deploymentsetting`.
#[derive(Clone)]
pub struct SelfServeStore {
    pub pool: Pool,
}

impl SelfServeStore {
    pub fn new(pool: Pool) -> SelfServeStore {
        SelfServeStore { pool }
    }

    pub async fn stored(&self, key: &str) -> Result<Option<String>, StoreFault> {
        let rows = self
            .pool
            .rows(&format!(
                r#"SELECT "value" FROM "$deploymentsetting" WHERE "key" = {}"#,
                sql_lit(key)
            ))
            .await
            .map_err(|e| {
                crate::store_failure::pool_fault(e, "the provisioning setting could not be read")
            })?;
        Ok(rows.first().and_then(|r| r[0].clone()))
    }

    pub async fn put(&self, key: &str, value: &str, by: &str, at: u64) -> Result<(), StoreFault> {
        self.pool
            .rows(&format!(
                r#"INSERT INTO "$deploymentsetting" ("key", "value", "updated_by", "updated_at")
                   VALUES ({}, {}, {}, {at})
                   ON CONFLICT ("key") DO UPDATE SET "value" = EXCLUDED."value",
                     "updated_by" = EXCLUDED."updated_by", "updated_at" = EXCLUDED."updated_at""#,
                sql_lit(key),
                sql_lit(value),
                sql_lit(by),
            ))
            .await
            .map_err(|e| {
                crate::store_failure::pool_fault(e, "the provisioning setting could not be written")
            })?;
        Ok(())
    }

    /// The settings in force. A stored value that no longer parses reads as
    /// the default rather than failing every sign-in.
    pub async fn get(&self) -> Result<Setting, StoreFault> {
        let mut s = Setting::default();
        if let Some(v) = self.stored(MODE_KEY).await? {
            s.mode = SelfServe::parse(&v).unwrap_or_default();
        }
        if let Some(v) = self.stored(PER_HOUR_KEY).await? {
            s.per_hour = Limit::parse(&v).unwrap_or(s.per_hour);
        }
        Ok(s)
    }

    /// Change what is given; `None` leaves a setting alone.
    pub async fn set(
        &self,
        mode: Option<SelfServe>,
        per_hour: Option<Limit>,
        by: &str,
        at: u64,
    ) -> Result<Setting, StoreFault> {
        if let Some(m) = mode {
            self.put(MODE_KEY, m.word(), by, at).await?;
        }
        if let Some(l) = per_hour {
            self.put(PER_HOUR_KEY, &l.word(), by, at).await?;
        }
        self.get().await
    }

    /// How many active own tenants the deployment holds, for the census and
    /// `/health/deep`.
    pub async fn own_tenants(&self) -> Option<u64> {
        count_own_tenants(&self.pool).await
    }
}

/// Active own tenants, `None` when the registry cannot be read.
pub async fn count_own_tenants(pool: &Pool) -> Option<u64> {
    let rows = pool
        .rows(
            r#"SELECT count(*) FROM "$spaces"
               WHERE "own_of" IS NOT NULL AND "state" = 'active'"#,
        )
        .await
        .ok()?;
    rows.first()?.first()?.as_deref()?.parse().ok()
}

/// The self-serve settings in force, for the deployment owner's status
/// surface (`/health/deep`, owner ruling 2026-10-05, `small-readbacks`).
/// The claim code it also named was removed (owner, 2026-10-30). `None`
/// when the settings cannot be read, so an unreadable setting is not shown
/// as `off`.
pub async fn readback(pool: &Pool) -> Option<serde_json::Value> {
    let s = SelfServeStore::new(pool.clone()).get().await.ok()?;
    Some(json!({
        "mode": s.mode.word(),
        "signupsPerHour": s.per_hour.word(),
    }))
}

/// The census line: the setting in force and how many own tenants exist.
pub async fn census_line(pool: &Pool) -> Option<String> {
    let s = SelfServeStore::new(pool.clone()).get().await.ok()?;
    let own = count_own_tenants(pool)
        .await
        .map_or_else(|| "unreadable".to_string(), |n| n.to_string());
    Some(match s.mode {
        SelfServe::Off => format!("self-serve off ({MODE_ENV}); {own} own tenants"),
        SelfServe::OnSignup => format!(
            "self-serve on-signup; {} sign-ups an hour; {own} own tenants",
            s.per_hour.word()
        ),
    })
}

/// Which count a check is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counted {
    /// A registration ceremony without a ticket.
    Registration,
    /// The hook giving a person a tenant.
    Provision,
}

impl Counted {
    pub fn kind(self) -> &'static str {
        match self {
            Counted::Registration => "register",
            Counted::Provision => "provision",
        }
    }
}

/// What the hook did, for the answer of `/auth/complete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Given {
    /// The setting is `off`: nothing ran.
    Nothing,
    /// The person's own tenant, active.
    Space(String),
    /// Being built by another request.
    InProgress,
    /// The provision failed; the sign-in still succeeded.
    Failed,
    /// A sign-up limit is reached.
    LimitReached,
}

impl Given {
    /// The two fields of the answer.
    pub fn fields(&self) -> (Option<&str>, Option<&'static str>) {
        match self {
            Given::Nothing => (None, None),
            Given::Space(s) => (Some(s.as_str()), None),
            Given::InProgress => (None, Some("in progress")),
            Given::Failed => (None, Some("failed")),
            Given::LimitReached => (None, Some("limit reached")),
        }
    }
}

/// What a person is told while setting up their tenant is stuck.
pub const STUCK_REASON: &str = "setting up your account is taking longer than it should. \
     It keeps trying on its own, and the deployment owner has been told. You can leave this \
     page and come back";
