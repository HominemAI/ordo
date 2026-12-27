//! API keys: keys the granter issues under one `grant <name> as itself`
//! block (`design-public-path.md` §7, increment K1; owner, 2026-12-27).
//!
//! The grant defines what every key under it may reach. A key may be
//! narrowed when it is made ([`Narrowing`]): one tenant, read only, some of
//! the grant's ops. It is never wider than its grant.
//!
//! - **Stored** in `$grantkeys`, in the granter deployment's database.
//!   [`GrantKeys`] is the one client of the table, with one typed error
//!   ([`GrantKeyError`]).
//! - **The secret is answered once**, by the issue. The row keeps its
//!   SHA-256 ([`Credential::SecretHash`]). A row can also hold an Ed25519
//!   public key ([`Credential::PublicKey`]); nothing issues one yet.
//! - **Every act is recorded** ([`ISSUED`], [`REVOKED`]) on the
//!   deployment's stream, never with the secret.
//!
//! The door does not admit a key yet: that is increment K2.

use std::fmt;
use std::sync::Arc;

use ordo_api::{ErrorCode, ExecError};
use ordo_env::{Number, Unit};
use ordo_evolution::tenants::{self, State};
use ordo_exec::{sql_lit, Pool, PoolError, TextRow};
use ordo_identity::hashed_secret;
use serde_json::{json, Map, Value};

use crate::grantee_grants::{self, Expanded, GRANTABLE_PLATFORM_OPS};

/// `std.deployment.issueKey($grant, $name, ...)`: answers the key once.
pub const ISSUE: &str = "std.deployment.issueKey";
/// `std.deployment.keys`: every key, never a secret or a hash.
pub const KEYS: &str = "std.deployment.keys";
/// `std.deployment.revokeKey($key)`.
pub const REVOKE: &str = "std.deployment.revokeKey";
pub const OPS: [&str; 3] = [ISSUE, KEYS, REVOKE];

/// The audit act for a key issued.
pub const ISSUED: &str = "grant-key-issued";
/// The audit act for a key revoked.
pub const REVOKED: &str = "grant-key-revoked";

/// How long a key lives when its issuer gives no end, in days. 0 is no end.
pub const DEFAULT_DAYS: Number =
    Number::new("ORDO_GRANT_KEY_DEFAULT_DAYS", Unit::Days, 90).at_most(3_650);
/// The most live keys under one grant.
pub const MAX_PER_GRANT: Number = Number::new("ORDO_GRANT_KEYS_MAX_PER_GRANT", Unit::Count, 20)
    .at_least(1)
    .at_most(1_000);

/// What a key's name begins with, so it is never a deployment's handle.
pub const NAME_PREFIX: &str = "key-";
/// What the key a caller presents begins with; then its id, `:`, its secret.
pub const KEY_PREFIX: &str = "ordo-key-v1:";
/// What a secret's hash is bound to.
const HASH_DOMAIN: &str = "ordo.grantkey.v1";
/// A key id's length: visible, and names the key without its secret.
const ID_LEN: usize = 16;

const DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$grantkeys" (
  "key_id"     text    PRIMARY KEY,
  "credential" text    NOT NULL CHECK ("credential" IN ('secret-sha256', 'ed25519')),
  "material"   text    NOT NULL UNIQUE,
  "name"       text    NOT NULL,
  "grant"      text    NOT NULL,
  "label"      text    NOT NULL,
  "tenant"     text,
  "read_only"  boolean NOT NULL,
  "ops"        text,
  "metadata"   text    NOT NULL,
  "created_by" text    NOT NULL,
  "created_at" bigint  NOT NULL,
  "expires_at" bigint,
  "revoked_at" bigint,
  "revoked_by" text
)"#;

const COLUMNS: &str = r#""key_id", "credential", "material", "name", "grant", "label", "tenant",
  "read_only"::text, "ops", "metadata", "created_by", "created_at", "expires_at", "revoked_at",
  "revoked_by""#;

/// How a caller proves it has the key, and what is stored to check it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// The caller sends a secret. This is its SHA-256.
    SecretHash(String),
    /// The caller signs. This is its Ed25519 public key, base64url.
    PublicKey(String),
}

impl Credential {
    /// The word in the `credential` column.
    pub fn word(&self) -> &'static str {
        match self {
            Credential::SecretHash(_) => "secret-sha256",
            Credential::PublicKey(_) => "ed25519",
        }
    }

    fn material(&self) -> &str {
        match self {
            Credential::SecretHash(m) | Credential::PublicKey(m) => m,
        }
    }

    fn read(word: &str, material: String) -> Option<Credential> {
        match word {
            "secret-sha256" => Some(Credential::SecretHash(material)),
            "ed25519" => Some(Credential::PublicKey(material)),
            _ => None,
        }
    }
}

/// What one key may do less than its grant. Nothing set is the whole grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Narrowing {
    /// The one tenant it reaches.
    pub tenant: Option<String>,
    /// Only the grant's reads.
    pub read_only: bool,
    /// Only these of the grant's ops, sorted.
    pub ops: Option<Vec<String>>,
}

impl Narrowing {
    /// Refuse a narrowing that names an op `grant` does not give a call as
    /// itself. A platform op a grant may name acts for a person, so no key
    /// reaches it.
    fn within(&self, grant: &Expanded) -> Result<(), GrantKeyError> {
        let Some(ops) = &self.ops else {
            return Ok(());
        };
        if ops.is_empty() {
            return Err(GrantKeyError::NoOps);
        }
        let outside: Vec<String> = ops
            .iter()
            .filter(|o| !grant.ops.contains(o) || GRANTABLE_PLATFORM_OPS.contains(&o.as_str()))
            .cloned()
            .collect();
        if outside.is_empty() {
            Ok(())
        } else {
            Err(GrantKeyError::Wider {
                grant: grant.name.clone(),
                ops: outside,
            })
        }
    }
}

/// When a new key ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Life {
    /// After [`DEFAULT_DAYS`].
    #[default]
    Default,
    /// Never.
    NoEnd,
    /// After this many seconds.
    Secs(u64),
}

/// What an issuer asks for.
#[derive(Debug, Clone, Default)]
pub struct NewKey {
    pub grant: String,
    pub name: String,
    pub label: String,
    pub narrowing: Narrowing,
    pub life: Life,
    /// Kept and answered back, never read.
    pub metadata: Map<String, Value>,
}

/// One stored key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRow {
    pub id: String,
    pub credential: Credential,
    pub name: String,
    pub grant: String,
    pub label: String,
    pub narrowing: Narrowing,
    pub metadata: Map<String, Value>,
    pub created_by: String,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    pub revoked_at: Option<u64>,
    pub revoked_by: Option<String>,
}

impl KeyRow {
    /// `live`, `expired` or `revoked`, at `now`.
    pub fn state(&self, now: u64) -> &'static str {
        if self.revoked_at.is_some() {
            "revoked"
        } else if self.expires_at.is_some_and(|end| end <= now) {
            "expired"
        } else {
            "live"
        }
    }

    /// The key as a list shows it: never the secret or its hash.
    pub fn json(&self, now: u64) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "grant": self.grant,
            "label": self.label,
            "credential": self.credential.word(),
            "tenant": self.narrowing.tenant,
            "readOnly": self.narrowing.read_only,
            "ops": self.narrowing.ops,
            "metadata": self.metadata,
            "createdBy": self.created_by,
            "createdAt": self.created_at,
            "expiresAt": self.expires_at,
            "state": self.state(now),
            "revokedAt": self.revoked_at,
            "revokedBy": self.revoked_by,
        })
    }

    fn read(r: &TextRow) -> Option<KeyRow> {
        let text = |i: usize| r.get(i).cloned().flatten();
        let num = |i: usize| text(i).and_then(|v| v.parse::<u64>().ok());
        Some(KeyRow {
            id: text(0)?,
            credential: Credential::read(&text(1)?, text(2)?)?,
            name: text(3)?,
            grant: text(4)?,
            label: text(5)?,
            narrowing: Narrowing {
                tenant: text(6),
                read_only: text(7)? == "true",
                // A list that does not read drops the row: a key never
                // comes back wider than it was made.
                ops: match text(8) {
                    None => None,
                    Some(list) => Some(serde_json::from_str(&list).ok()?),
                },
            },
            metadata: serde_json::from_str(&text(9)?).ok()?,
            created_by: text(10)?,
            created_at: num(11)?,
            // As above: an end that does not read is not "no end".
            expires_at: match text(12) {
                None => None,
                Some(end) => Some(end.parse().ok()?),
            },
            revoked_at: match text(13) {
                None => None,
                Some(at) => Some(at.parse().ok()?),
            },
            revoked_by: text(14),
        })
    }
}

/// A key just issued: its row, and the key itself, which nothing keeps.
#[derive(Debug, Clone)]
pub struct Issued {
    pub row: KeyRow,
    pub key: String,
}

/// Why a key was not issued, listed or revoked.
#[derive(Debug)]
pub enum GrantKeyError {
    /// The serving version has no such grant.
    NoGrant { grant: String },
    /// The grant takes calls for a person only.
    NotAsItself { grant: String },
    /// The name does not follow the rule.
    BadName { name: String },
    /// A live key has the name.
    NameInUse { name: String },
    /// A key of another grant had the name. A tenant let that name in under
    /// that grant, so it does not move to one with other ops.
    NameOfAnotherGrant { name: String, grant: String },
    /// The grant has as many live keys as it may.
    TooMany { grant: String, max: u64 },
    /// The narrowing names ops the grant does not give.
    Wider { grant: String, ops: Vec<String> },
    /// The narrowing names no op at all.
    NoOps,
    /// The one tenant it is for is not a tenant here.
    NoTenant { tenant: String },
    /// The end it was given is not one.
    BadLife,
    /// No key has the id.
    NoKey { id: String },
    /// The database did not answer.
    Store(PoolError),
}

impl fmt::Display for GrantKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrantKeyError::NoGrant { grant } => write!(
                f,
                "the serving version has no `grant {grant}`. Fix: add \
                 `grant {grant} as itself {{ … }}` to this deployment's file, and apply"
            ),
            GrantKeyError::NotAsItself { grant } => write!(
                f,
                "`grant {grant}` takes calls on behalf of a person only, and a key calls as \
                 itself. Fix: mark it `grant {grant} as itself {{ … }}` in this deployment's \
                 file, and apply"
            ),
            GrantKeyError::BadName { name } => write!(
                f,
                "`$name` `{name}` is not a key's name: `{NAME_PREFIX}`, then lowercase letters, \
                 digits and dashes, at most 63 characters in all. Fix: for example \
                 `{NAME_PREFIX}billing`"
            ),
            GrantKeyError::NameInUse { name } => write!(
                f,
                "a live key is already named `{name}`. Fix: choose another name, or revoke that \
                 key with {REVOKE}"
            ),
            GrantKeyError::NameOfAnotherGrant { name, grant } => write!(
                f,
                "`{name}` was the name of a key under `grant {grant}`, and a name stays with its \
                 grant: a tenant that let it in chose those ops. Fix: choose another name"
            ),
            GrantKeyError::TooMany { grant, max } => write!(
                f,
                "`grant {grant}` already has {max} live keys, the most it may. Fix: revoke one \
                 with {REVOKE}, or raise {} (now {max}, at most {})",
                MAX_PER_GRANT.name, MAX_PER_GRANT.cap
            ),
            GrantKeyError::Wider { grant, ops } => write!(
                f,
                "a key reaches no more than its grant, and `grant {grant}` does not give a call \
                 as itself: {}. Fix: leave them out of `$ops`, or add them to the grant in this \
                 deployment's file, and apply",
                ops.join(", ")
            ),
            GrantKeyError::NoOps => write!(
                f,
                "`$ops` names no op. Fix: name at least 1 of the grant's ops, or leave `$ops` \
                 out for all of them"
            ),
            GrantKeyError::NoTenant { tenant } => write!(
                f,
                "`$tenant` `{tenant}` is not a tenant of this deployment. Fix: pass the id \
                 `std.deployment.tenants` lists"
            ),
            GrantKeyError::BadLife => write!(
                f,
                "`$expires` is a duration of at least 1 second, like `30d`, or `0` for a key \
                 with no end. Left out, {} decides",
                DEFAULT_DAYS.name
            ),
            GrantKeyError::NoKey { id } => {
                write!(f, "no key has the id `{id}`; {KEYS} lists them")
            }
            GrantKeyError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for GrantKeyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GrantKeyError::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PoolError> for GrantKeyError {
    fn from(e: PoolError) -> GrantKeyError {
        GrantKeyError::Store(e)
    }
}

impl From<GrantKeyError> for ExecError {
    fn from(e: GrantKeyError) -> ExecError {
        let code = match &e {
            GrantKeyError::Store(p) => {
                return ExecError::of_store(p, ErrorCode::SpaceUnavailable, p.to_string())
            }
            GrantKeyError::NoKey { .. } => ErrorCode::NotFound,
            GrantKeyError::TooMany { .. } => ErrorCode::TenantRefused,
            _ => ErrorCode::InvalidParam,
        };
        ExecError::new(code, e.to_string())
    }
}

/// The numbers a deployment owner sets.
#[derive(Debug, Clone, Copy)]
pub struct KeySettings {
    /// [`DEFAULT_DAYS`].
    pub default_days: u64,
    /// [`MAX_PER_GRANT`].
    pub max_per_grant: u64,
}

impl KeySettings {
    /// The settings in force, which the boot has checked.
    pub fn in_force() -> KeySettings {
        KeySettings {
            default_days: DEFAULT_DAYS.checked(),
            max_per_grant: MAX_PER_GRANT.checked(),
        }
    }

    /// When a key made at `now` with `life` ends.
    fn end(&self, life: Life, now: u64) -> Result<Option<u64>, GrantKeyError> {
        let secs = match life {
            Life::NoEnd => return Ok(None),
            Life::Default if self.default_days == 0 => return Ok(None),
            Life::Default => DEFAULT_DAYS.duration(self.default_days).as_secs(),
            Life::Secs(0) => return Err(GrantKeyError::BadLife),
            Life::Secs(n) => n,
        };
        match now.checked_add(secs) {
            Some(end) if i64::try_from(end).is_ok() => Ok(Some(end)),
            _ => Err(GrantKeyError::BadLife),
        }
    }
}

/// The keys, kept in the granter deployment's database: the one client of
/// `$grantkeys`.
pub struct GrantKeys {
    pool: Pool,
    settings: KeySettings,
    /// The security stream each act is recorded on. `None` in a test that
    /// wires none.
    stream: Option<Arc<ordo_secevent::Recorder>>,
}

impl GrantKeys {
    pub fn new(pool: Pool, settings: KeySettings) -> GrantKeys {
        GrantKeys {
            pool,
            settings,
            stream: None,
        }
    }

    /// Record every act on this stream.
    pub fn with_stream(mut self, stream: Arc<ordo_secevent::Recorder>) -> GrantKeys {
        self.stream = Some(stream);
        self
    }

    pub async fn ensure_table(&self) -> Result<(), GrantKeyError> {
        Ok(self.pool.ensure_ddl(DDL).await?)
    }

    /// Issue a key with a secret, for `by`, the principal who asked.
    /// `home` is the deployment's own space.
    pub async fn issue(
        &self,
        new: NewKey,
        home: &str,
        by: &str,
        now: u64,
    ) -> Result<Issued, GrantKeyError> {
        if !new.name.starts_with(NAME_PREFIX)
            || new.name.len() == NAME_PREFIX.len()
            || !ordo_identity::peer_token::valid_handle(&new.name)
        {
            return Err(GrantKeyError::BadName { name: new.name });
        }
        let grant = grantee_grants::serving(&self.pool)
            .await?
            .into_iter()
            .find(|g| !g.provider && g.name == new.grant)
            .ok_or_else(|| GrantKeyError::NoGrant {
                grant: new.grant.clone(),
            })?;
        if !grant.as_itself {
            return Err(GrantKeyError::NotAsItself { grant: new.grant });
        }
        new.narrowing.within(&grant)?;
        if let Some(tenant) = &new.narrowing.tenant {
            let there = tenant == home
                || tenants::lookup(&self.pool, tenant)
                    .await?
                    .is_some_and(|t| matches!(t.state, State::Active | State::Paused));
            if !there {
                return Err(GrantKeyError::NoTenant {
                    tenant: tenant.clone(),
                });
            }
        }
        let expires_at = self.settings.end(new.life, now)?;

        let id = hashed_secret::mint()[..ID_LEN].to_string();
        let secret = hashed_secret::mint();
        let row = KeyRow {
            credential: Credential::SecretHash(hash_of(&secret)),
            name: new.name,
            grant: new.grant,
            label: new.label,
            narrowing: new.narrowing,
            metadata: new.metadata,
            created_by: by.to_string(),
            created_at: now,
            expires_at,
            revoked_at: None,
            revoked_by: None,
            id,
        };
        self.insert(&row, now).await?;
        self.record(ISSUED, &row, by, now);
        Ok(Issued {
            key: format!("{KEY_PREFIX}{}:{secret}", row.id),
            row,
        })
    }

    /// Store a new key, once its name is free and its grant has room. The
    /// lock holds off another issue between the check and the write;
    /// reads go on.
    async fn insert(&self, row: &KeyRow, now: u64) -> Result<(), GrantKeyError> {
        let tx = self.pool.begin().await?;
        tx.rows(r#"LOCK TABLE "$grantkeys" IN SHARE ROW EXCLUSIVE MODE"#)
            .await?;
        let held = tx
            .rows(&format!(
                r#"SELECT "name", "grant",
                     ("revoked_at" IS NULL AND ("expires_at" IS NULL OR "expires_at" > {now}))::text
                   FROM "$grantkeys" WHERE "name" = {} OR "grant" = {}"#,
                sql_lit(&row.name),
                sql_lit(&row.grant)
            ))
            .await?;
        if let Some(refusal) = self.no_room(row, &held) {
            tx.rollback().await?;
            return Err(refusal);
        }
        let text = |v: &Option<String>| v.as_deref().map_or("NULL".to_string(), sql_lit);
        let ops = row.narrowing.ops.as_ref().map(|ops| json!(ops).to_string());
        tx.rows(&format!(
            r#"INSERT INTO "$grantkeys" ("key_id", "credential", "material", "name", "grant",
                 "label", "tenant", "read_only", "ops", "metadata", "created_by", "created_at",
                 "expires_at")
               VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {})"#,
            sql_lit(&row.id),
            sql_lit(row.credential.word()),
            sql_lit(row.credential.material()),
            sql_lit(&row.name),
            sql_lit(&row.grant),
            sql_lit(&row.label),
            text(&row.narrowing.tenant),
            row.narrowing.read_only,
            text(&ops),
            sql_lit(&json!(row.metadata).to_string()),
            sql_lit(&row.created_by),
            row.created_at,
            row.expires_at
                .map_or("NULL".to_string(), |end| end.to_string()),
        ))
        .await?;
        Ok(tx.commit().await?)
    }

    /// Why `row` may not be stored beside `held`: (name, grant, live) of
    /// each key with its name or under its grant.
    fn no_room(&self, row: &KeyRow, held: &[TextRow]) -> Option<GrantKeyError> {
        let cell = |r: &TextRow, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let live = |r: &TextRow| cell(r, 2) == "true";
        for r in held.iter().filter(|r| cell(r, 0) == row.name) {
            if live(r) {
                return Some(GrantKeyError::NameInUse {
                    name: row.name.clone(),
                });
            }
            if cell(r, 1) != row.grant {
                return Some(GrantKeyError::NameOfAnotherGrant {
                    name: row.name.clone(),
                    grant: cell(r, 1),
                });
            }
        }
        let under = held
            .iter()
            .filter(|r| cell(r, 1) == row.grant && live(r))
            .count() as u64;
        (under >= self.settings.max_per_grant).then(|| GrantKeyError::TooMany {
            grant: row.grant.clone(),
            max: self.settings.max_per_grant,
        })
    }

    /// Every key, oldest first, ended ones included.
    pub async fn list(&self) -> Result<Vec<KeyRow>, GrantKeyError> {
        let rows = self
            .pool
            .rows(&format!(
                r#"SELECT {COLUMNS} FROM "$grantkeys" ORDER BY "created_at", "key_id""#
            ))
            .await?;
        Ok(rows.iter().filter_map(KeyRow::read).collect())
    }

    /// End a key now. One already revoked stays as it was, and nothing is
    /// recorded.
    pub async fn revoke(&self, id: &str, by: &str, now: u64) -> Result<KeyRow, GrantKeyError> {
        let changed = self
            .pool
            .rows(&format!(
                r#"UPDATE "$grantkeys" SET "revoked_at" = {now}, "revoked_by" = {}
                   WHERE "key_id" = {} AND "revoked_at" IS NULL RETURNING {COLUMNS}"#,
                sql_lit(by),
                sql_lit(id)
            ))
            .await?;
        if let Some(row) = changed.first().and_then(KeyRow::read) {
            self.record(REVOKED, &row, by, now);
            return Ok(row);
        }
        self.pool
            .rows(&format!(
                r#"SELECT {COLUMNS} FROM "$grantkeys" WHERE "key_id" = {}"#,
                sql_lit(id)
            ))
            .await?
            .first()
            .and_then(KeyRow::read)
            .ok_or_else(|| GrantKeyError::NoKey { id: id.to_string() })
    }

    fn record(&self, act: &str, row: &KeyRow, by: &str, at: u64) {
        let Some(stream) = &self.stream else {
            return;
        };
        let n = &row.narrowing;
        ordo_signin::enrolment::record(
            stream,
            &ordo_signin::enrolment::Act {
                act,
                detail: format!(
                    "key={} name={} grant={} tenant={} read_only={} ops={} expires_at={}",
                    row.id,
                    row.name,
                    row.grant,
                    n.tenant.as_deref().unwrap_or("any"),
                    n.read_only,
                    n.ops.as_ref().map_or("all".to_string(), |o| o.join(",")),
                    row.expires_at
                        .map_or("none".to_string(), |end| end.to_string()),
                ),
                by: Some(by),
                tenant: None,
                deployment: true,
                at,
            },
        );
    }
}

/// The hash a key's secret is stored under.
pub fn hash_of(secret: &str) -> String {
    hashed_secret::hash_of(HASH_DOMAIN, secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant() -> Expanded {
        Expanded {
            name: "billing".into(),
            provider: false,
            as_itself: true,
            ops: vec![
                "addNote".into(),
                "std.notes.list".into(),
                grantee_grants::SET_GRANTEE.into(),
            ],
        }
    }

    fn only(ops: &[&str]) -> Narrowing {
        Narrowing {
            ops: Some(ops.iter().map(|s| s.to_string()).collect()),
            ..Narrowing::default()
        }
    }

    #[test]
    fn a_narrowing_wider_than_its_grant_is_refused_naming_the_ops() {
        assert!(Narrowing::default().within(&grant()).is_ok());
        assert!(only(&["addNote"]).within(&grant()).is_ok());
        let why = only(&["addNote", "dropAll"])
            .within(&grant())
            .unwrap_err()
            .to_string();
        assert!(
            why.contains("does not give a call as itself: dropAll."),
            "{why}"
        );
        // It comes with `as itself`, and acts for a person: no key's.
        assert!(only(&[grantee_grants::SET_GRANTEE])
            .within(&grant())
            .is_err());
        assert!(matches!(
            only(&[]).within(&grant()),
            Err(GrantKeyError::NoOps)
        ));
    }

    #[test]
    fn a_key_ends_after_the_default_unless_it_or_the_setting_says_no_end() {
        let s = |default_days| KeySettings {
            default_days,
            max_per_grant: 1,
        };
        assert_eq!(DEFAULT_DAYS.default(), 90);
        let ends = |days, life| s(days).end(life, 1_000).unwrap();
        assert_eq!(ends(90, Life::Default), Some(1_000 + 90 * 86_400));
        assert_eq!(ends(0, Life::Default), None);
        assert_eq!(ends(90, Life::NoEnd), None);
        assert_eq!(ends(0, Life::Secs(60)), Some(1_060));
        for bad in [Life::Secs(0), Life::Secs(u64::MAX - 5_000)] {
            assert!(matches!(s(90).end(bad, 1_000), Err(GrantKeyError::BadLife)));
        }
    }
}
