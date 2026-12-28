//! API keys: keys the granter issues under one `grant <name> as itself`
//! block (`design-public-path.md` §7, increment K1; owner, 2026-12-27).
//!
//! The grant defines what every key under it may reach. A key may be
//! narrowed when it is made ([`Narrowing`]): one tenant, read only, some of
//! the grant's ops, written as the grant block's own lines are. It is never
//! wider than its grant.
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
//! - **The door checks a key from memory** ([`HeldKeys`], increment K2).
//!   Each replica holds the keys, read again with the memberships whenever
//!   `ordo.members` is announced and on the access refresh tick. The replica
//!   that issued or revoked a key holds the change at once.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use ordo_api::{mac::ct_eq, ErrorCode, ExecError};
use ordo_env::{Number, Unit};
use ordo_evolution::tenants::{self, State};
use ordo_exec::{sql_lit, Pool, PoolError, TextRow};
use ordo_identity::hashed_secret;
use ordo_schema::grant_reach::{decide, Matcher};
use ordo_syntax::{GrantLine, GrantPattern};
use serde_json::{json, Map, Value};

use crate::grantee_grants::{self, Expanded, GRANTABLE_PLATFORM_OPS};

/// `std.deployment.issueKey($grant, $name, ...)`: answers the key once.
pub const ISSUE: &str = "std.deployment.issueKey";
/// `std.deployment.keys`: every key, never a secret or a hash.
pub const KEYS: &str = "std.deployment.keys";
/// `std.deployment.revokeKey($key)`.
pub const REVOKE: &str = "std.deployment.revokeKey";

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

/// The most lines `$ops` takes. Every replica reads each live key's lines
/// again when the keys change, and each call tries them all.
pub const OPS_MAX_LINES: Number = Number::new("ORDO_GRANT_KEY_OPS_MAX_LINES", Unit::Count, 100)
    .at_least(1)
    .at_most(1_000);
/// The most bytes in those lines together.
pub const OPS_MAX_BYTES: Number = Number::new("ORDO_GRANT_KEY_OPS_MAX_BYTES", Unit::Bytes, 8_192)
    .at_least(256)
    .at_most(65_536);
/// `on` lets a key call an op that asks for a reauth. Off, the door refuses
/// it, naming the op and this setting: a key has no person to reauth.
pub const PASS_REAUTH_ENV: &str = "ORDO_GRANT_KEYS_PASS_REAUTH";
/// `on` admits a key sent from a browser. Off, the door refuses it: every
/// visitor of a page can read a key the page holds.
pub const FROM_BROWSERS_ENV: &str = "ORDO_GRANT_KEYS_FROM_BROWSERS";

/// What a key's name begins with, so it is never a deployment's handle.
pub const NAME_PREFIX: &str = "key-";
/// What the key a caller presents begins with; then its id, `:`, its secret.
pub const KEY_PREFIX: &str = "ordo-key-v1:";
/// The calling space of every key, in a tenant's list of who it let in
/// (`crate::space_grantees`): a key calls from no space of its own.
pub const CALLING_SPACE: &str = "key";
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

/// Is this bearer an API key? By its form alone: [`HeldKeys::prove`] checks
/// it.
pub fn is_key_shape(token: &str) -> bool {
    token.starts_with(KEY_PREFIX)
}

/// Is this caller's name a key's? No deployment calls under one
/// (`peer_door` in the host refuses it).
pub fn is_key_name(name: &str) -> bool {
    name.starts_with(NAME_PREFIX)
}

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
    /// Only the grant's ops these lines open. They are a grant block's
    /// lines, in order: an op name, a `/regex/`, `*`, and `!` before one
    /// takes ops away. The last line that matches an op decides.
    pub ops: Option<Vec<String>>,
}

/// The lines `$ops` names: one per line of text, or separated by commas. A
/// comma inside `/…/` belongs to the pattern.
pub fn lines_of(list: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    let (mut pattern, mut escaped) = (false, false);
    for c in list.chars() {
        if c == '\n' || (c == ',' && !pattern) {
            out.push(std::mem::take(&mut line));
            (pattern, escaped) = (false, false);
            continue;
        }
        if c == '/' && !escaped {
            pattern = !pattern;
        }
        escaped = c == '\\' && !escaped;
        line.push(c);
    }
    out.push(line);
    out.iter()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// One line, read by the parser a grant block is read by.
fn parse_line(text: &str) -> Result<GrantLine, GrantKeyError> {
    let bad = |why: String| GrantKeyError::BadLine {
        line: text.to_string(),
        why,
    };
    let block = ordo_syntax::parse_program(&format!("grant k {{\n  {text}\n}}\n"))
        .map_err(|e| bad(e.message))?;
    match block.grants.as_slice() {
        [g] if g.lines.len() == 1 => Ok(g.lines[0].clone()),
        _ => Err(bad("it is not one line of a grant block".into())),
    }
}

/// A narrowing's lines, ready to match op names as the grant's own do.
struct OpLines {
    matchers: Vec<Matcher>,
    negated: Vec<bool>,
}

impl OpLines {
    fn of(lines: &[GrantLine]) -> Result<OpLines, GrantKeyError> {
        let matchers = lines
            .iter()
            .map(|l| {
                Matcher::of(&l.pattern).map_err(|e| GrantKeyError::BadLine {
                    line: l.text(),
                    why: e.to_string().lines().last().unwrap_or("").trim().into(),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(OpLines {
            matchers,
            negated: lines.iter().map(|l| l.negated).collect(),
        })
    }

    /// Do these lines open any of `ops`?
    fn open_any(&self, ops: &[String]) -> bool {
        !decide(&self.matchers, &self.negated, ops, None).is_empty()
    }
}

impl Narrowing {
    /// Does it leave `space` in the key's reach? A tenant must let the key in
    /// besides (`crate::space_grantees`).
    pub fn reaches(&self, space: &str) -> bool {
        match &self.tenant {
            Some(tenant) => tenant == space,
            None => true,
        }
    }

    /// This narrowing, checked against `grant` as it is now, its lines as
    /// they are stored. Refused: a line that names an op the grant does not
    /// give a call as itself, a pattern that matches none of them, and lines
    /// that open nothing. A platform op a grant may name acts for a person,
    /// so no key reaches it.
    ///
    /// A pattern may also match ops outside the grant (`*` does), and ops a
    /// later version adds. That cannot be refused here, so the door opens
    /// only what the lines and the grant both open ([`HeldKey::opens`]).
    fn within(&self, grant: &Expanded) -> Result<Narrowing, GrantKeyError> {
        let Some(given) = &self.ops else {
            return Ok(self.clone());
        };
        let lines = given
            .iter()
            .map(|l| parse_line(l))
            .collect::<Result<Vec<_>, _>>()?;
        let reach: Vec<String> = as_itself_ops(grant).cloned().collect();
        let outside: Vec<String> = lines
            .iter()
            .filter_map(|l| match &l.pattern {
                GrantPattern::Op(name) if !reach.contains(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        if !outside.is_empty() {
            return Err(GrantKeyError::Wider {
                grant: grant.name.clone(),
                ops: outside,
            });
        }
        let read = OpLines::of(&lines)?;
        if let Some(i) = read
            .matchers
            .iter()
            .position(|m| !reach.iter().any(|o| m.matches(o)))
        {
            return Err(GrantKeyError::MatchesNothing {
                grant: grant.name.clone(),
                line: lines[i].text(),
            });
        }
        if !read.open_any(&reach) {
            return Err(GrantKeyError::NoOps);
        }
        Ok(Narrowing {
            ops: Some(lines.iter().map(GrantLine::text).collect()),
            ..self.clone()
        })
    }
}

/// The ops `grant` gives a call as itself: all but the platform ops, which
/// act for a person.
pub fn as_itself_ops(grant: &Expanded) -> impl Iterator<Item = &String> {
    grant
        .ops
        .iter()
        .filter(|o| !GRANTABLE_PLATFORM_OPS.contains(&o.as_str()))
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
    /// The narrowing opens no op at all.
    NoOps,
    /// The narrowing has more lines, or more bytes, than it may.
    OpsTooLong {
        given: usize,
        max: u64,
        setting: &'static Number,
    },
    /// A line of the narrowing is not one a grant block takes.
    BadLine { line: String, why: String },
    /// A pattern of the narrowing matches none of the grant's ops.
    MatchesNothing { grant: String, line: String },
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
                "`$ops` opens no op. Fix: name at least 1 of the grant's ops, or leave `$ops` \
                 out for all of them. A `!` line takes ops away from the lines above it, so \
                 begin with `*`"
            ),
            GrantKeyError::OpsTooLong {
                given,
                max,
                setting,
            } => write!(
                f,
                "`$ops` has {given} {}, and a key's narrowing takes at most {max}. Fix: use fewer \
                 or wider patterns, or raise {} (now {max}, at most {})",
                if setting.unit == Unit::Bytes {
                    "bytes"
                } else {
                    "lines"
                },
                setting.name,
                setting.cap
            ),
            GrantKeyError::BadLine { line, why } => write!(
                f,
                "`$ops` line `{line}`: {why}. Fix: write it as a line of a `grant` block: an op \
                 name, a `/regex/` or `*`, with `!` before it to take ops away. One per line, or \
                 separated by commas"
            ),
            GrantKeyError::MatchesNothing { grant, line } => write!(
                f,
                "`$ops` line `{line}` matches no op `grant {grant}` gives a call as itself. Fix: \
                 change the pattern, or leave the line out"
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

impl GrantKeyError {
    /// Did the store fail in a way that passes by itself?
    pub fn is_passing(&self) -> bool {
        matches!(self, GrantKeyError::Store(p) if p.is_passing())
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
    /// [`OPS_MAX_LINES`].
    pub ops_max_lines: u64,
    /// [`OPS_MAX_BYTES`].
    pub ops_max_bytes: u64,
}

impl KeySettings {
    /// The settings in force, which the boot has checked.
    pub fn in_force() -> KeySettings {
        KeySettings {
            default_days: DEFAULT_DAYS.checked(),
            max_per_grant: MAX_PER_GRANT.checked(),
            ops_max_lines: OPS_MAX_LINES.checked(),
            ops_max_bytes: OPS_MAX_BYTES.checked(),
        }
    }

    /// Refuse a narrowing longer than it may be, before any of it is read.
    fn fits(&self, ops: Option<&[String]>) -> Result<(), GrantKeyError> {
        let ops = ops.unwrap_or_default();
        let bytes: usize = ops.iter().map(String::len).sum();
        for (given, max, setting) in [
            (ops.len(), self.ops_max_lines, &OPS_MAX_LINES),
            (bytes, self.ops_max_bytes, &OPS_MAX_BYTES),
        ] {
            if given as u64 > max {
                return Err(GrantKeyError::OpsTooLong {
                    given,
                    max,
                    setting,
                });
            }
        }
        Ok(())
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
    /// The door's keys on this replica, told of each change at once.
    held: Option<Arc<HeldKeys>>,
}

/// Every key, oldest first, ended ones included.
async fn read_all(pool: &Pool) -> Result<Vec<KeyRow>, PoolError> {
    let rows = pool
        .rows(&format!(
            r#"SELECT {COLUMNS} FROM "$grantkeys" ORDER BY "created_at", "key_id""#
        ))
        .await?;
    Ok(rows.iter().filter_map(KeyRow::read).collect())
}

/// One key as the door holds it, its narrowing ready to match.
pub struct HeldKey {
    row: KeyRow,
    ops: Option<OpLines>,
    /// Ended when it was read. It opens nothing, so its lines are not read.
    ended: bool,
}

impl HeldKey {
    fn of(row: KeyRow, now: u64) -> Result<HeldKey, GrantKeyError> {
        let ended = row.state(now) != "live";
        let ops = match &row.narrowing.ops {
            _ if ended => None,
            None => None,
            Some(lines) => {
                let lines = lines
                    .iter()
                    .map(|l| parse_line(l))
                    .collect::<Result<Vec<_>, _>>()?;
                Some(OpLines::of(&lines)?)
            }
        };
        Ok(HeldKey { row, ops, ended })
    }

    pub fn row(&self) -> &KeyRow {
        &self.row
    }

    /// Does the key's narrowing leave it `op`? The grant is asked beside
    /// this, never in place of it.
    pub fn opens(&self, op: &str) -> bool {
        match &self.ops {
            _ if self.ended => false,
            None => true,
            Some(lines) => lines.open_any(&[op.to_string()]),
        }
    }
}

#[derive(Default)]
struct Held {
    by_id: HashMap<String, Arc<HeldKey>>,
    /// The key a name stands for now: a name is free again once its key has
    /// ended.
    by_name: HashMap<String, Arc<HeldKey>>,
    /// How many keys this replica wrote itself. A read that began before
    /// one of them is older than it.
    written: u64,
}

impl Held {
    /// Read `row` and hold it. One whose narrowing does not read is not
    /// held, so it opens nothing.
    fn put(&mut self, row: KeyRow, now: u64) {
        let id = row.id.clone();
        match HeldKey::of(row, now) {
            Ok(k) => self.hold(Arc::new(k)),
            Err(e) => {
                eprintln!("API key {id}: its narrowing does not read, so it is refused ({e})");
                self.by_id.remove(&id);
                self.by_name.retain(|_, k| k.row.id != id);
            }
        }
    }

    fn hold(&mut self, key: Arc<HeldKey>) {
        let id = key.row.id.clone();
        let newer = match self.by_name.get(&key.row.name) {
            None => true,
            Some(was) if was.row.id == id => true,
            Some(was) => {
                was.row.revoked_at.is_some()
                    || (key.row.revoked_at.is_none() && key.row.created_at >= was.row.created_at)
            }
        };
        if newer {
            self.by_name.insert(key.row.name.clone(), key.clone());
        }
        self.by_id.insert(id, key);
    }
}

/// The keys held in memory by one replica: what the granter's door proves a
/// caller's key against, with no database read. One per deployment, shared
/// by the door and the ops that issue and revoke, as
/// [`crate::space_grantees::LetIn`] is.
///
/// Ended keys are held too, so whoever still sends one is told it is
/// revoked or expired. Such a row is a few hundred bytes, its patterns are
/// not read, and only the deployment owner makes one.
#[derive(Default)]
pub struct HeldKeys {
    held: RwLock<Held>,
    /// One read at a time, from the query to the install, so an older read
    /// never replaces a newer one.
    reading: tokio::sync::Mutex<()>,
}

impl HeldKeys {
    /// The key `presented` proves, whatever its state. `None` for an unknown
    /// id and a wrong secret alike. A row with a public key is proved by no
    /// secret.
    pub fn prove(&self, presented: &str) -> Option<Arc<HeldKey>> {
        let (id, secret) = presented.strip_prefix(KEY_PREFIX)?.split_once(':')?;
        let hash = hash_of(secret);
        let key = self
            .held
            .read()
            .expect("held keys")
            .by_id
            .get(id)
            .cloned()?;
        let holds = match &key.row.credential {
            Credential::SecretHash(stored) => ct_eq(stored.as_bytes(), hash.as_bytes()),
            Credential::PublicKey(_) => false,
        };
        holds.then_some(key)
    }

    /// The live key named `name`, at `now`.
    pub fn live_named(&self, name: &str, now: u64) -> Option<Arc<HeldKey>> {
        let held = self.held.read().expect("held keys");
        held.by_name
            .get(name)
            .filter(|k| k.row.state(now) == "live")
            .cloned()
    }

    /// Hold one key as written on this replica.
    fn put(&self, row: KeyRow, now: u64) {
        let mut held = self.held.write().expect("held keys");
        held.written += 1;
        held.put(row, now);
    }

    /// Read every key, and hold exactly those. A deployment that never made
    /// the table holds none. A failed read keeps what is held.
    pub async fn reload(&self, pool: &Pool, now: u64) -> Result<usize, GrantKeyError> {
        self.reload_from(|| read_all(pool), now).await
    }

    /// [`HeldKeys::reload`], with the rows from `read`. Rows read before a
    /// key was issued or revoked here are older than that write, so they are
    /// read again and never installed: a revoked key does not come back.
    async fn reload_from<F>(&self, read: impl Fn() -> F, now: u64) -> Result<usize, GrantKeyError>
    where
        F: std::future::Future<Output = Result<Vec<KeyRow>, PoolError>>,
    {
        let _one = self.reading.lock().await;
        loop {
            let (written, was) = {
                let held = self.held.read().expect("held keys");
                (held.written, held.by_id.clone())
            };
            let rows = match read().await {
                Ok(rows) => rows,
                Err(e) if e.is_missing_table() => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            let mut fresh = Held {
                written,
                ..Held::default()
            };
            for row in rows {
                let ended = row.state(now) != "live";
                match was.get(&row.id) {
                    // Unchanged: its patterns are not read again.
                    Some(k) if k.row == row && k.ended == ended => fresh.hold(k.clone()),
                    _ => fresh.put(row, now),
                }
            }
            let n = fresh.by_id.len();
            let mut held = self.held.write().expect("held keys");
            if held.written == written {
                *held = fresh;
                return Ok(n);
            }
        }
    }
}

impl GrantKeys {
    pub fn new(pool: Pool, settings: KeySettings) -> GrantKeys {
        GrantKeys {
            pool,
            settings,
            stream: None,
            held: None,
        }
    }

    /// Tell this replica's door of each key issued or revoked, as it is
    /// written. Other replicas read them again on `ordo.members`.
    pub fn with_held(mut self, held: Arc<HeldKeys>) -> GrantKeys {
        self.held = Some(held);
        self
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    fn hold(&self, row: &KeyRow, now: u64) {
        if let Some(held) = &self.held {
            held.put(row.clone(), now);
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
        self.settings.fits(new.narrowing.ops.as_deref())?;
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
        let narrowing = new.narrowing.within(&grant)?;
        if let Some(tenant) = &narrowing.tenant {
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
            narrowing,
            metadata: new.metadata,
            created_by: by.to_string(),
            created_at: now,
            expires_at,
            revoked_at: None,
            revoked_by: None,
            id,
        };
        self.insert(&row, now).await?;
        self.hold(&row, now);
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
        Ok(read_all(&self.pool).await?)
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
            self.hold(&row, now);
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
    fn a_narrowing_takes_the_lines_a_grant_block_takes() {
        let lines = lines_of("*, !/std\\..{1,9}\\/x/ ,addNote\n!addNote\n");
        assert_eq!(lines, ["*", "!/std\\..{1,9}\\/x/", "addNote", "!addNote"]);

        let kept = |ops: &[&str]| only(ops).within(&grant()).map(|n| n.ops.unwrap());
        // The order is kept: the last line that matches an op decides.
        assert_eq!(kept(&["*", "!/std\\..*/"]).unwrap(), ["*", "!/std\\..*/"]);
        for (bad, says) in [
            (&["/edit.*/"][..], "matches no op `grant billing` gives"),
            (&["/(/"][..], "`$ops` line `/(/`"),
            (&["add Note"][..], "`$ops` line `add Note`"),
            (&["!addNote"][..], "begin with `*`"),
            (&["addNote", "!/add.*/"][..], "opens no op"),
            (&["!dropAll", "*"][..], "itself: dropAll."),
        ] {
            let why = kept(bad).unwrap_err().to_string();
            assert!(why.contains(says), "{bad:?}: {why}");
        }
    }

    fn row(id: &str, name: &str, ops: Option<&[&str]>) -> KeyRow {
        KeyRow {
            id: id.into(),
            credential: Credential::SecretHash(hash_of("s3cret")),
            name: name.into(),
            grant: "billing".into(),
            label: String::new(),
            narrowing: ops.map(only).unwrap_or_default(),
            metadata: Map::new(),
            created_by: "dep_owner".into(),
            created_at: 10,
            expires_at: Some(100),
            revoked_at: None,
            revoked_by: None,
        }
    }

    #[test]
    fn a_held_key_is_proved_by_its_own_secret_and_a_name_stands_for_its_live_key() {
        let held = HeldKeys::default();
        held.put(row("k1", "key-a", Some(&["*", "!addNote"])), 50);
        let key = held.prove("ordo-key-v1:k1:s3cret").expect("its secret");
        assert!(key.opens("std.notes.list") && !key.opens("addNote"));
        for wrong in [
            "ordo-key-v1:k1:other",
            "ordo-key-v1:k2:s3cret",
            "ordo-key-v1:k1",
            "k1:s3cret",
        ] {
            assert!(held.prove(wrong).is_none(), "{wrong}");
        }
        let named = |now| held.live_named("key-a", now).map(|k| k.row().id.clone());
        assert_eq!(named(99).as_deref(), Some("k1"));
        assert_eq!(named(100), None, "expired");

        // Revoked, then its name given to another key.
        held.put(
            KeyRow {
                revoked_at: Some(20),
                ..row("k1", "key-a", None)
            },
            50,
        );
        assert_eq!(named(50), None, "revoked");
        held.put(row("k2", "key-a", None), 50);
        assert_eq!(named(50).as_deref(), Some("k2"));

        // A public key is proved by no secret, and a narrowing that does not
        // read opens nothing.
        held.put(
            KeyRow {
                credential: Credential::PublicKey(hash_of("s3cret")),
                ..row("k3", "key-c", None)
            },
            50,
        );
        assert!(held.prove("ordo-key-v1:k3:s3cret").is_none());
        held.put(row("k4", "key-d", Some(&["/(/"])), 50);
        assert!(held.prove("ordo-key-v1:k4:s3cret").is_none());
        assert!(held.live_named("key-d", 50).is_none());
    }

    #[test]
    fn an_ended_key_opens_nothing_and_its_lines_are_not_read() {
        let held = HeldKeys::default();
        // Lines that would not read, on a key already ended.
        held.put(row("k1", "key-a", Some(&["/(/"])), 100);
        let key = held.prove("ordo-key-v1:k1:s3cret").expect("still named");
        assert_eq!(key.row().state(100), "expired");
        assert!(!key.opens("addNote"));
    }

    /// The race: a read begins, the key is revoked here, and the read ends
    /// with the row as it was. A regression admits the revoked key again
    /// until the next refresh.
    #[tokio::test]
    async fn a_read_that_began_before_a_revocation_does_not_bring_the_key_back() {
        let held = HeldKeys::default();
        let live = row("k1", "key-a", None);
        let revoked = KeyRow {
            revoked_at: Some(20),
            ..live.clone()
        };
        held.put(live.clone(), 50);
        let reads = std::cell::Cell::new(0);
        let n = held
            .reload_from(
                || {
                    reads.set(reads.get() + 1);
                    let rows = if reads.get() == 1 {
                        held.put(revoked.clone(), 50);
                        vec![live.clone()]
                    } else {
                        vec![revoked.clone()]
                    };
                    async move { Ok(rows) }
                },
                50,
            )
            .await
            .expect("read");
        assert_eq!((n, reads.get()), (1, 2), "the older rows are read again");
        assert!(held.live_named("key-a", 50).is_none());
        let key = held.prove("ordo-key-v1:k1:s3cret").expect("held");
        assert_eq!(key.row().state(50), "revoked");
    }

    #[test]
    fn a_narrowing_past_its_most_lines_or_bytes_is_refused_naming_the_setting() {
        let s = KeySettings {
            default_days: 90,
            max_per_grant: 20,
            ops_max_lines: 2,
            ops_max_bytes: 10,
        };
        let ops = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(s.fits(None).is_ok());
        assert!(s.fits(Some(&ops(&["addNote", "*"]))).is_ok());
        let why = s.fits(Some(&ops(&["*", "*", "*"]))).unwrap_err();
        assert!(why.to_string().contains(OPS_MAX_LINES.name), "{why}");
        let why = s.fits(Some(&ops(&["addNoteLong"]))).unwrap_err();
        assert!(why.to_string().contains(OPS_MAX_BYTES.name), "{why}");
    }

    #[test]
    fn a_key_ends_after_the_default_unless_it_or_the_setting_says_no_end() {
        let s = |default_days| KeySettings {
            default_days,
            max_per_grant: 1,
            ops_max_lines: 100,
            ops_max_bytes: 8_192,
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
