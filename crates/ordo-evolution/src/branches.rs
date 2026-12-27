//! **Dev branches are tenants on their own version** (`plan-versions.md`
//! §3.3, §4 row 5; `plan-environments.md` §2.2, ruled 2026-10-01).
//!
//! # The path
//!
//! `ordo apply <dir> --branch feature-x` is `std.deployment.apply` with a
//! `branch` parameter. On the first step of the chain (dev) it:
//!
//! 1. maps the branch name to a tenant name, strictly ([`tenant_name`]),
//!    and refuses a name another branch or another tenant holds;
//! 2. stores the version and does not activate it: the deployment keeps
//!    serving what it served (`apply_op::run_with`, `activate: false`);
//! 3. makes the branch's tenant the first time, with a database of its own
//!    and the person applying as its founding owner
//!    (`TenantOps::create`, the one way a tenant is made);
//! 4. brings that database to the version and pins the tenant to it.
//!
//! An apply again to the same branch moves its tenant to the new version.
//! Several branches are served at once, each on its own version (ruled
//! 2026-10-08, environments ask 6).
//!
//! # What a branch never touches
//!
//! Main's database and main's tenants. A branch's tables live in its own
//! database, so its additions are never in main's, and nothing is dropped
//! on return to main (D5).
//!
//! # Removal
//!
//! Only by command: `ordo branches delete <branch> --reason "..."`
//! (`std.deployment.deleteBranch`). A merge never deletes one (the
//! Supabase UAT loss, row g35). The tenant is retired and reaped: its
//! database dropped, its keys destroyed. Branches not applied to for
//! `branch.idle_list_after` are marked idle in the list, never removed.
//!
//! # The seed step
//!
//! A new branch tenant is filled by the CLI after the apply answers
//! `created`, through the door, as its owner (`ordo apply --seed <file>`).
//! The rows go through the write protocol, so sealed fields are sealed.
//!
//! The ops that call the apply, make and reap tenants (apply, delete,
//! the door) are in the host, `crate::branch_ops`; this is the record
//! they keep and what the rest of evolution reads from it.

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::{sql_lit, Pool, PoolError};
use serde_json::{json, Value};

use crate::apply_refused::ApplyRefused;
use crate::environments::EnvironmentRefusal;

/// Every branch tenant's name starts with this.
pub const TENANT_PREFIX: &str = "branch-";

/// The longest branch name taken.
pub const MAX_BRANCH_CHARS: usize = 100;

/// The setting for when an unused branch is listed as idle.
pub const IDLE_SETTING: &str = "branch.idle_list_after";
/// Its environment variable.
pub const IDLE_ENV: &str = "ORDO_BRANCH_IDLE_LIST_AFTER";
/// Its value when unset: 30 days.
pub const IDLE_DEFAULT_SECS: u64 = 30 * 24 * 3600;

const COLUMNS: &str = "\"branch\", \"tenant\", \"space\", \"version\", \"actor\", \
     \"created_at\"::text, \"applied_at\"::text";

/// **The `@` numbers on main's line**: every declared number stored here,
/// less those of versions a branch stored first and that were never
/// activated. What main's rising-number check counts
/// (`schema_apply::name_version`), so a branch at 0.5.x never refuses
/// main's 0.4.0. A version main activates counts from then on.
pub async fn main_declared_versions(pool: &Pool) -> Result<Vec<String>, PoolError> {
    const ALL: &str = "SELECT DISTINCT \"declared\" FROM \"$artifacts\" WHERE \"declared\" <> ''";
    const MAINS: &str = "SELECT DISTINCT a.\"declared\" FROM \"$artifacts\" a \
         WHERE a.\"declared\" <> '' \
         AND NOT EXISTS (SELECT 1 FROM \"$branch_versions\" b WHERE b.\"version\" = a.\"version\" \
           AND NOT EXISTS (SELECT 1 FROM \"$activations\" x WHERE x.\"version\" = a.\"version\"))";
    let rows = match pool.rows(MAINS).await {
        Ok(rows) => rows,
        // No branch ever stored a version, or nothing was ever activated.
        Err(e) if e.is_missing_table() => match pool.rows(ALL).await {
            Ok(rows) => rows,
            Err(e) if e.is_missing_table() => return Ok(vec![]),
            Err(e) => return Err(e),
        },
        Err(e) => return Err(e),
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect())
}

/// Why a branch op was refused. Each names what fixes it.
#[derive(Debug)]
pub enum BranchRefusal {
    /// The branch name is not one. Fix the input.
    Name(String),
    /// Another branch maps to the same tenant name. Delete it, or rename.
    Collision {
        branch: String,
        other: String,
        tenant: String,
    },
    /// A tenant that is not a branch holds the name.
    TenantTaken { tenant: String, branch: String },
    /// This deployment is not the first step of its chain.
    NotDev(EnvironmentRefusal),
    /// This server gives no tenant a database of its own.
    NoDatabases,
    /// No branch has that name.
    Missing { branch: String },
    /// The apply itself refused.
    Apply(ApplyRefused),
    /// Making, moving or removing the tenant failed.
    Tenant(String),
    /// A reason is missing or too long.
    Reason(String),
    /// A setting value that does not read.
    Setting(String),
    /// The database failed. Retry.
    Store(PoolError),
}

impl std::fmt::Display for BranchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BranchRefusal::Name(why) | BranchRefusal::Reason(why) | BranchRefusal::Setting(why) => {
                write!(f, "{why}")
            }
            BranchRefusal::Collision {
                branch,
                other,
                tenant,
            } => write!(
                f,
                "branch `{branch}` maps to tenant `{tenant}`, which branch `{other}` already \
                 holds. Branch names map to tenant names strictly, so 2 branches that differ \
                 only in case or in `/`, `.` and `_` collide. Delete the other: `ordo \
                 branches delete {other} --reason \"...\"`, or rename this branch"
            ),
            BranchRefusal::TenantTaken { tenant, branch } => write!(
                f,
                "tenant `{tenant}` exists and is not a branch, so branch `{branch}` cannot \
                 take its name. Rename the branch"
            ),
            BranchRefusal::NotDev(e) => write!(
                f,
                "branches live in dev, the first step of the chain. {e}. Apply the branch \
                 there: `ordo apply <path> --branch <name> --host <dev>`"
            ),
            BranchRefusal::NoDatabases => write!(
                f,
                "a branch is a tenant with a database of its own, and this server gives no \
                 tenant a database. Run the dev deployment with tenant databases (the \
                 runtime's tenant cluster, ORDO_TENANT_PG_HOST or the deployment's own)"
            ),
            BranchRefusal::Missing { branch } => write!(
                f,
                "no branch is named `{branch}`. List them: `ordo branches list`"
            ),
            BranchRefusal::Apply(e) => write!(f, "{e}"),
            BranchRefusal::Tenant(why) => write!(f, "{why}"),
            BranchRefusal::Store(e) => write!(f, "{e}"),
        }
    }
}

impl From<PoolError> for BranchRefusal {
    fn from(e: PoolError) -> Self {
        BranchRefusal::Store(e)
    }
}

impl BranchRefusal {
    /// The door's answer, keeping the apply's own code and a store's class.
    pub fn to_exec_error(&self, what: &str) -> ExecError {
        let message = format!("{what}: {self}");
        match self {
            BranchRefusal::Name(_) | BranchRefusal::Reason(_) | BranchRefusal::Setting(_) => {
                ExecError::new(ErrorCode::InvalidParam, message)
            }
            BranchRefusal::Collision { .. } | BranchRefusal::TenantTaken { .. } => {
                ExecError::new(ErrorCode::Duplicate, message)
            }
            BranchRefusal::NotDev(_) | BranchRefusal::NoDatabases => {
                ExecError::new(ErrorCode::ApplyRefused, message)
            }
            BranchRefusal::Missing { .. } => ExecError::new(ErrorCode::NotFound, message),
            BranchRefusal::Apply(e) => ExecError::new(e.code(), message),
            BranchRefusal::Tenant(_) => ExecError::new(ErrorCode::TenantRefused, message),
            BranchRefusal::Store(e) => {
                ExecError::of_fault(e.class(), ErrorCode::SpaceUnavailable, message)
            }
        }
    }
}

/// **A branch name's tenant name.** Strict and one way: lower case, each
/// run of `/`, `.`, `_` and `-` one `-`, then [`TENANT_PREFIX`]. A branch
/// name is 1 to [`MAX_BRANCH_CHARS`] of letters, digits, `/`, `.`, `_` and
/// `-`, with at least one letter or digit.
pub fn tenant_name(branch: &str) -> Result<String, BranchRefusal> {
    let b = branch.trim();
    let ok = !b.is_empty()
        && b.chars().count() <= MAX_BRANCH_CHARS
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
        && b.chars().any(|c| c.is_ascii_alphanumeric());
    if !ok {
        return Err(BranchRefusal::Name(format!(
            "`{b}` is not a branch name: 1 to {MAX_BRANCH_CHARS} characters, letters, \
             digits, `/`, `.`, `_` and `-`, with at least one letter or digit"
        )));
    }
    let mut out = String::from(TENANT_PREFIX);
    let mut dash = true;
    for c in b.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    Ok(out)
}

/// One branch as recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub branch: String,
    pub tenant: String,
    pub space: String,
    pub version: String,
    pub actor: String,
    pub created_at: u64,
    pub applied_at: u64,
}

impl Branch {
    fn parse(row: &[Option<String>]) -> Branch {
        let cell = |i: usize| row.get(i).and_then(|c| c.clone()).unwrap_or_default();
        Branch {
            branch: cell(0),
            tenant: cell(1),
            space: cell(2),
            version: cell(3),
            actor: cell(4),
            created_at: cell(5).parse().unwrap_or(0),
            applied_at: cell(6).parse().unwrap_or(0),
        }
    }

    /// Unused for at least `idle_after` seconds at `now`.
    pub fn idle(&self, now: u64, idle_after: u64) -> bool {
        now.saturating_sub(self.applied_at) >= idle_after
    }

    pub fn to_json(&self, now: u64, idle_after: u64) -> Value {
        json!({
            "branch": self.branch,
            "tenant": self.tenant,
            "space": self.space,
            "version": self.version,
            "actor": self.actor,
            "createdAt": self.created_at,
            "appliedAt": self.applied_at,
            "idle": self.idle(now, idle_after),
        })
    }
}

/// Every branch, by name. A deployment that never made one answers none.
pub async fn list(pool: &Pool) -> Result<Vec<Branch>, BranchRefusal> {
    match pool
        .rows(&format!(
            "SELECT {COLUMNS} FROM \"$branches\" ORDER BY \"branch\""
        ))
        .await
    {
        Ok(rows) => Ok(rows.iter().map(|r| Branch::parse(r)).collect()),
        Err(e) if e.is_missing_table() => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

/// One branch by its name.
pub async fn get(pool: &Pool, branch: &str) -> Result<Option<Branch>, BranchRefusal> {
    Ok(list(pool)
        .await?
        .into_iter()
        .find(|b| b.branch == branch.trim()))
}

/// `branch.idle_list_after` in seconds: `<n>d`, `<n>h`, `<n>m` or `<n>s`.
pub fn parse_idle(value: &str) -> Option<u64> {
    let v = value.trim();
    let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = n.parse().ok()?;
    let per = match unit {
        "d" => 86_400,
        "h" => 3_600,
        "m" => 60,
        "s" => 1,
        _ => return None,
    };
    (n > 0).then(|| n.checked_mul(per)).flatten()
}

/// The idle setting from [`IDLE_ENV`] alone: the default a stored value
/// replaces. 30 days when unset.
pub fn idle_after_from_env() -> u64 {
    idle_from_env().0
}

/// [`IDLE_ENV`] over its value: 30 days when unset or empty. `Err` says what
/// is wrong with one that does not read, and refuses the boot.
pub fn idle_from(raw: Option<&str>) -> Result<u64, String> {
    match raw.filter(|v| !v.trim().is_empty()) {
        None => Ok(IDLE_DEFAULT_SECS),
        Some(v) => parse_idle(v).ok_or_else(|| {
            format!("`{v}` is not <n>d, <n>h, <n>m or <n>s, from 1; unset it for the default, 30d")
        }),
    }
}

/// [`IDLE_ENV`], and what is wrong with it when it does not read. A server
/// does not boot with one that does not; a tool that skipped the check
/// lists with the default and says so.
pub fn idle_from_env() -> (u64, Option<String>) {
    match idle_from(std::env::var(IDLE_ENV).ok().as_deref()) {
        Ok(secs) => (secs, None),
        Err(why) => (
            IDLE_DEFAULT_SECS,
            Some(format!("{IDLE_ENV}: {why}. Listed with the default")),
        ),
    }
}

/// The value stored for `branch.idle_list_after` in `$version_settings`,
/// the latest change; `None` when never set or cleared.
pub async fn stored_idle(pool: &Pool) -> Result<Option<String>, PoolError> {
    let rows = match pool
        .rows(&format!(
            "SELECT \"value\" FROM \"$version_settings\" WHERE \"setting\" = {} \
             ORDER BY \"seq\" DESC LIMIT 1",
            sql_lit(IDLE_SETTING)
        ))
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_missing_table() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(rows.first().and_then(|r| r.first().cloned().flatten()))
}

/// **The idle setting in force**: the stored value, else [`IDLE_ENV`],
/// else 30 days. With what is wrong with the value that did not read.
pub async fn idle_setting(pool: &Pool) -> Result<(u64, Option<String>), PoolError> {
    if let Some(v) = stored_idle(pool).await? {
        return Ok(match parse_idle(&v) {
            Some(secs) => (secs, None),
            None => {
                let (secs, _) = idle_from_env();
                (
                    secs,
                    Some(format!(
                        "{IDLE_SETTING} is stored as `{v}`, which does not read. Set it: \
                         `ordo branches set idle-list-after <n>d --reason \"...\"`"
                    )),
                )
            }
        });
    }
    Ok(idle_from_env())
}

/// **Set `branch.idle_list_after`**, or clear it with `default` (the
/// environment variable, then 30 days again), with who and why. Checked
/// first; kept in `$version_settings` beside the version settings.
pub async fn set_idle(
    pool: &Pool,
    value: &str,
    actor: &str,
    reason: &str,
    at: u64,
) -> Result<(u64, Option<String>), BranchRefusal> {
    let reason =
        crate::versions::check_reason(reason).map_err(|e| BranchRefusal::Reason(e.to_string()))?;
    let v = value.trim();
    let stored = if v == "default" {
        None
    } else if parse_idle(v).is_some() {
        Some(v.to_string())
    } else {
        return Err(BranchRefusal::Setting(format!(
            "`{v}` is not a value for {IDLE_SETTING}: use <n>d, <n>h, <n>m or <n>s, from 1, or \
             `default` to read {IDLE_ENV} again"
        )));
    };
    pool.rows(crate::versions::SETTINGS_DDL).await?;
    pool.rows(&format!(
        "INSERT INTO \"$version_settings\" (\"setting\", \"value\", \"actor\", \"reason\", \"at\") \
         VALUES ({}, {}, {}, {}, {at})",
        sql_lit(IDLE_SETTING),
        stored.as_deref().map(sql_lit).unwrap_or_else(|| "NULL".into()),
        sql_lit(actor),
        sql_lit(&reason),
    ))
    .await?;
    Ok(idle_setting(pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_name_maps_to_one_tenant_name() {
        assert_eq!(tenant_name("feature-x").unwrap(), "branch-feature-x");
        assert_eq!(tenant_name("Feature/X").unwrap(), "branch-feature-x");
        assert_eq!(tenant_name("feature__x").unwrap(), "branch-feature-x");
        assert_eq!(
            tenant_name("adam/notes.v3").unwrap(),
            "branch-adam-notes-v3"
        );
        assert_eq!(tenant_name("-x-").unwrap(), "branch-x");
    }

    #[test]
    fn a_name_that_is_not_a_branch_is_refused_naming_the_rule() {
        for bad in ["", "  ", "---", "a b", "x;drop", &"a".repeat(101)] {
            let e = tenant_name(bad).unwrap_err().to_string();
            assert!(e.contains("not a branch name"), "{bad}: {e}");
        }
    }

    #[test]
    fn the_idle_setting_reads_days_hours_minutes_seconds() {
        assert_eq!(parse_idle("30d"), Some(30 * 86_400));
        assert_eq!(parse_idle("2h"), Some(7_200));
        assert_eq!(parse_idle("5m"), Some(300));
        assert_eq!(parse_idle("1s"), Some(1));
        assert_eq!(parse_idle("0d"), None);
        assert_eq!(parse_idle("3w"), None);
        assert_eq!(parse_idle("d"), None);
    }

    #[test]
    fn a_collision_names_the_command_that_frees_the_name() {
        let e = BranchRefusal::Collision {
            branch: "Feature/X".into(),
            other: "feature-x".into(),
            tenant: "branch-feature-x".into(),
        };
        assert!(e
            .to_string()
            .contains("ordo branches delete feature-x --reason"));
    }
}
