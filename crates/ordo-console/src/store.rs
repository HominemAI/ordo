//! The console's own database (`plan-console.md` 5.2): its tables, its
//! migrations, and every statement the console runs.
//!
//! Reached through the one database client (`ordo_exec::Pool`), opened with
//! `Pool::connect_own` so it gets none of a deployment's tables. Every
//! failure is the client's typed `PoolError`, carried up inside
//! [`ConsoleError::Store`].
//!
//! Every row is keyed by a deployment handle (`plan-console.md` 11). Open
//! source holds one deployment; the private operator later holds many and
//! nothing here changes.

use ordo_exec::{sql_lit, Pool, PoolLimits, TextRow};

use crate::config::{DatabaseSettings, DATABASE_URL_ENV};
use crate::error::ConsoleError;

/// The console's migrations, in order. A migration is never edited once
/// shipped; a change is a new one. Unused since people sign in at the
/// identity service: `owner`, `passkeys`, `sessions`, `recovery_codes`,
/// `setup_codes` and `credentials`.
const MIGRATIONS: &[(i32, &str)] = &[(1, MIGRATION_1), (2, MIGRATION_2), (3, MIGRATION_3)];

const MIGRATION_1: &str = r#"
CREATE TABLE deployments (
  handle      text   PRIMARY KEY,
  door_url    text,
  mode        text   NOT NULL CHECK (mode IN ('supervise', 'door-only')),
  created_at  bigint NOT NULL
);
CREATE TABLE owner (
  id          text   PRIMARY KEY,
  deployment  text   NOT NULL REFERENCES deployments (handle),
  label       text   NOT NULL,
  created_at  bigint NOT NULL,
  removed_at  bigint
);
CREATE TABLE passkeys (
  deployment      text    NOT NULL REFERENCES deployments (handle),
  credential_id   text    NOT NULL,
  owner_id        text    NOT NULL REFERENCES owner (id),
  algorithm       bigint  NOT NULL,
  public_key      text    NOT NULL,
  sign_count      bigint  NOT NULL,
  user_handle     text    NOT NULL,
  backup_eligible boolean NOT NULL,
  backed_up       boolean NOT NULL,
  registered_at   bigint  NOT NULL,
  last_used_at    bigint  NOT NULL DEFAULT 0,
  PRIMARY KEY (deployment, credential_id)
);
CREATE TABLE sessions (
  id_hash      text    PRIMARY KEY,
  deployment   text    NOT NULL REFERENCES deployments (handle),
  owner_id     text    NOT NULL REFERENCES owner (id),
  created_at   bigint  NOT NULL,
  last_seen_at bigint  NOT NULL,
  touched_at   bigint,
  must_enrol   boolean NOT NULL DEFAULT false,
  ended_at     bigint,
  ended_why    text
);
CREATE INDEX sessions_by_owner ON sessions (deployment, owner_id) WHERE ended_at IS NULL;
CREATE TABLE recovery_codes (
  id          bigserial PRIMARY KEY,
  deployment  text   NOT NULL REFERENCES deployments (handle),
  owner_id    text   NOT NULL REFERENCES owner (id),
  lookup      text   NOT NULL,
  hash        text   NOT NULL,
  issued_at   bigint NOT NULL,
  used_at     bigint,
  voided_at   bigint
);
CREATE UNIQUE INDEX recovery_codes_live ON recovery_codes (deployment, lookup)
  WHERE used_at IS NULL AND voided_at IS NULL;
CREATE TABLE setup_codes (
  code_hash   text   PRIMARY KEY,
  deployment  text   NOT NULL REFERENCES deployments (handle),
  kind        text   NOT NULL CHECK (kind IN ('first-run', 'invite', 'recover')),
  owner_id    text   REFERENCES owner (id),
  issued_by   text   NOT NULL,
  issued_at   bigint NOT NULL,
  expires_at  bigint,
  used_at     bigint,
  voided_at   bigint
);
CREATE TABLE revisions (
  deployment  text   NOT NULL REFERENCES deployments (handle),
  number      bigint NOT NULL,
  settings    jsonb  NOT NULL DEFAULT '{}',
  secret_refs jsonb  NOT NULL DEFAULT '[]',
  actor       text   NOT NULL,
  reason      text   NOT NULL DEFAULT '',
  outcome     text,
  created_at  bigint NOT NULL,
  PRIMARY KEY (deployment, number)
);
CREATE TABLE secrets (
  deployment  text   NOT NULL REFERENCES deployments (handle),
  name        text   NOT NULL,
  sealed      text   NOT NULL,
  created_at  bigint NOT NULL,
  PRIMARY KEY (deployment, name)
);
CREATE TABLE credentials (
  deployment  text   PRIMARY KEY REFERENCES deployments (handle),
  sealed      text   NOT NULL,
  created_at  bigint NOT NULL,
  rotated_at  bigint
);
CREATE TABLE audit (
  id          bigserial PRIMARY KEY,
  deployment  text   NOT NULL,
  at          bigint NOT NULL,
  actor       text   NOT NULL,
  action      text   NOT NULL,
  outcome     text   NOT NULL,
  detail      text   NOT NULL DEFAULT ''
);
CREATE INDEX audit_by_time ON audit (deployment, at);
"#;

/// Step 2, the supervisor (`plan-console.md` 6): which revision is live,
/// when a revision's outcome was decided and why, and managed secrets kept
/// by version so a rollback restores the value its revision named.
const MIGRATION_2: &str = r#"
ALTER TABLE deployments ADD COLUMN live_revision bigint;
ALTER TABLE revisions ADD COLUMN detail text NOT NULL DEFAULT '';
ALTER TABLE revisions ADD COLUMN decided_at bigint;
ALTER TABLE secrets ADD COLUMN version bigint NOT NULL DEFAULT 1;
ALTER TABLE secrets DROP CONSTRAINT secrets_pkey;
ALTER TABLE secrets ADD PRIMARY KEY (deployment, name, version);
"#;

/// Step 3, the console key's columns. Unused, as `credentials` is.
const MIGRATION_3: &str = r#"
ALTER TABLE credentials ADD COLUMN key_id text NOT NULL DEFAULT '';
ALTER TABLE credentials ADD COLUMN name text NOT NULL DEFAULT '';
ALTER TABLE credentials ADD COLUMN space text NOT NULL DEFAULT '';
"#;

/// One runtime revision as stored.
#[derive(Debug, Clone)]
pub struct RevisionRow {
    pub number: u64,
    /// `{"NAME": "value"}`.
    pub settings: String,
    /// `[{"name", "kind", ...}]`, never a value.
    pub secret_refs: String,
    pub actor: String,
    pub reason: String,
    /// `None` while it is being applied.
    pub outcome: Option<String>,
    pub detail: String,
    pub created_at: u64,
    pub decided_at: Option<u64>,
}

/// The console's database.
#[derive(Clone)]
pub struct Store {
    pool: Pool,
}

fn cell(row: &TextRow, i: usize) -> Option<&str> {
    row.get(i).and_then(|c| c.as_deref())
}

fn num(row: &TextRow, i: usize) -> Option<u64> {
    cell(row, i)
        .and_then(|v| v.parse::<i64>().ok())
        .map(|n| n.max(0) as u64)
}

fn opt_lit(v: Option<&str>) -> String {
    v.map(sql_lit).unwrap_or_else(|| "NULL".into())
}

impl Store {
    /// Open the console's database. A database that cannot be reached is a
    /// boot refusal naming the setting, with the client's error kept.
    pub async fn open(db: &DatabaseSettings) -> Result<Store, ConsoleError> {
        let pool = Pool::connect_own(db.pool.clone(), PoolLimits::default())
            .await
            .map_err(|e| {
                ConsoleError::setting_caused(
                    DATABASE_URL_ENV,
                    format!(
                        "names database `{}` on {}:{}, and it could not be opened",
                        db.pool.db, db.pool.host, db.pool.port
                    ),
                    format!(
                        "Check that Postgres is running and listening on {}:{}, then the host, \
                         port, role and password in {DATABASE_URL_ENV}, and that the database \
                         exists (CREATE DATABASE {})",
                        db.pool.host, db.pool.port, db.pool.db
                    ),
                    e,
                )
            })?;
        Ok(Store { pool })
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Run every migration not yet applied, each in its own transaction,
    /// under an advisory lock so two consoles booting together do not race.
    pub async fn migrate(&self, now: u64) -> Result<(), ConsoleError> {
        self.pool
            .rows(
                "CREATE TABLE IF NOT EXISTS console_migrations (\
                 version integer PRIMARY KEY, applied_at bigint NOT NULL)",
            )
            .await?;
        for (version, sql) in MIGRATIONS {
            let tx = self.pool.begin().await?;
            tx.rows("SELECT pg_advisory_xact_lock(726201801)").await?;
            let done = tx
                .rows(&format!(
                    "SELECT 1 FROM console_migrations WHERE version = {version}"
                ))
                .await?;
            if done.is_empty() {
                tx.rows(sql).await?;
                tx.rows(&format!(
                    "INSERT INTO console_migrations (version, applied_at) VALUES ({version}, {now})"
                ))
                .await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    /// Make sure the deployment's row is there, with the mode the console
    /// booted in.
    pub async fn ensure_deployment(
        &self,
        handle: &str,
        door_url: Option<&str>,
        mode: &str,
        now: u64,
    ) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "INSERT INTO deployments (handle, door_url, mode, created_at) \
                 VALUES ({}, {}, {}, {now}) \
                 ON CONFLICT (handle) DO UPDATE SET door_url = EXCLUDED.door_url, \
                 mode = EXCLUDED.mode",
                sql_lit(handle),
                opt_lit(door_url),
                sql_lit(mode)
            ))
            .await?;
        Ok(())
    }

    /// File a new runtime revision, numbered one past the last, with no
    /// outcome yet. The deployment's row is locked so two applies never
    /// take one number.
    pub async fn insert_revision(
        &self,
        dep: &str,
        settings: &str,
        secret_refs: &str,
        actor: &str,
        reason: &str,
        now: u64,
    ) -> Result<u64, ConsoleError> {
        let tx = self.pool.begin().await?;
        tx.rows(&format!(
            "SELECT 1 FROM deployments WHERE handle = {} FOR UPDATE",
            sql_lit(dep)
        ))
        .await?;
        let next = tx
            .rows(&format!(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM revisions WHERE deployment = {}",
                sql_lit(dep)
            ))
            .await?
            .first()
            .and_then(|r| num(r, 0))
            .unwrap_or(1);
        tx.rows(&format!(
            "INSERT INTO revisions (deployment, number, settings, secret_refs, actor, reason, \
             created_at) VALUES ({}, {next}, {}::jsonb, {}::jsonb, {}, {}, {now})",
            sql_lit(dep),
            sql_lit(settings),
            sql_lit(secret_refs),
            sql_lit(actor),
            sql_lit(reason)
        ))
        .await?;
        tx.commit().await?;
        Ok(next)
    }

    /// File a revision under the number the supervisor gave it, as `good`:
    /// the supervisor's live revision, when the console's history has no
    /// row of that number (revision 1, built by the supervisor from the
    /// container's variables). A row already there is left as it is.
    #[allow(clippy::too_many_arguments)]
    pub async fn mirror_revision(
        &self,
        dep: &str,
        number: u64,
        settings: &str,
        secret_refs: &str,
        actor: &str,
        reason: &str,
        now: u64,
    ) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "INSERT INTO revisions (deployment, number, settings, secret_refs, actor, \
                 reason, outcome, detail, created_at, decided_at) VALUES ({}, {number}, \
                 {}::jsonb, {}::jsonb, {}, {}, 'good', 'filed from the supervisor', {now}, \
                 {now}) ON CONFLICT DO NOTHING",
                sql_lit(dep),
                sql_lit(settings),
                sql_lit(secret_refs),
                sql_lit(actor),
                sql_lit(reason)
            ))
            .await?;
        Ok(())
    }

    /// Rewrite a revision's settings and secret references, keeping its
    /// number, author and outcome. Used once per row, at boot, to seal a
    /// secret a revision filed before step 2b held in plain.
    pub async fn reseal_revision(
        &self,
        dep: &str,
        number: u64,
        settings: &str,
        secret_refs: &str,
    ) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "UPDATE revisions SET settings = {}::jsonb, secret_refs = {}::jsonb \
                 WHERE deployment = {} AND number = {number}",
                sql_lit(settings),
                sql_lit(secret_refs),
                sql_lit(dep)
            ))
            .await?;
        Ok(())
    }

    /// Record how a revision ended: `good`, `refused`, `failed`, `crashed`.
    pub async fn decide_revision(
        &self,
        dep: &str,
        number: u64,
        outcome: &str,
        detail: &str,
        now: u64,
    ) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "UPDATE revisions SET outcome = {}, detail = {}, decided_at = {now} \
                 WHERE deployment = {} AND number = {number}",
                sql_lit(outcome),
                sql_lit(detail),
                sql_lit(dep)
            ))
            .await?;
        Ok(())
    }

    const REVISION_COLUMNS: &'static str = "number, settings::text, secret_refs::text, actor, \
         reason, outcome, detail, created_at, decided_at";

    fn revision_row(r: &TextRow) -> RevisionRow {
        RevisionRow {
            number: num(r, 0).unwrap_or(0),
            settings: cell(r, 1).unwrap_or("{}").to_string(),
            secret_refs: cell(r, 2).unwrap_or("[]").to_string(),
            actor: cell(r, 3).unwrap_or_default().to_string(),
            reason: cell(r, 4).unwrap_or_default().to_string(),
            outcome: cell(r, 5).map(str::to_string),
            detail: cell(r, 6).unwrap_or_default().to_string(),
            created_at: num(r, 7).unwrap_or(0),
            decided_at: num(r, 8),
        }
    }

    /// One revision.
    pub async fn revision(
        &self,
        dep: &str,
        number: u64,
    ) -> Result<Option<RevisionRow>, ConsoleError> {
        Ok(self
            .pool
            .rows(&format!(
                "SELECT {} FROM revisions WHERE deployment = {} AND number = {number}",
                Self::REVISION_COLUMNS,
                sql_lit(dep)
            ))
            .await?
            .first()
            .map(Self::revision_row))
    }

    /// The newest revisions first.
    pub async fn revisions(&self, dep: &str, limit: u64) -> Result<Vec<RevisionRow>, ConsoleError> {
        Ok(self
            .pool
            .rows(&format!(
                "SELECT {} FROM revisions WHERE deployment = {} ORDER BY number DESC LIMIT {limit}",
                Self::REVISION_COLUMNS,
                sql_lit(dep)
            ))
            .await?
            .iter()
            .map(Self::revision_row)
            .collect())
    }

    /// The revision the supervisor runs.
    pub async fn live_revision(&self, dep: &str) -> Result<Option<u64>, ConsoleError> {
        Ok(self
            .pool
            .rows(&format!(
                "SELECT live_revision FROM deployments WHERE handle = {}",
                sql_lit(dep)
            ))
            .await?
            .first()
            .and_then(|r| num(r, 0)))
    }

    pub async fn set_live_revision(&self, dep: &str, number: u64) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "UPDATE deployments SET live_revision = {number} WHERE handle = {}",
                sql_lit(dep)
            ))
            .await?;
        Ok(())
    }

    /// Store a new version of a managed secret, already sealed (hex), and
    /// return its version.
    pub async fn put_secret(
        &self,
        dep: &str,
        name: &str,
        sealed_hex: &str,
        now: u64,
    ) -> Result<u64, ConsoleError> {
        let rows = self
            .pool
            .rows(&format!(
                "INSERT INTO secrets (deployment, name, version, sealed, created_at) \
                 SELECT {d}, {n}, COALESCE(MAX(version), 0) + 1, {s}, {now} FROM secrets \
                 WHERE deployment = {d} AND name = {n} RETURNING version",
                d = sql_lit(dep),
                n = sql_lit(name),
                s = sql_lit(sealed_hex)
            ))
            .await?;
        Ok(rows.first().and_then(|r| num(r, 0)).unwrap_or(1))
    }

    /// One version of a managed secret, sealed (hex).
    pub async fn secret(
        &self,
        dep: &str,
        name: &str,
        version: u64,
    ) -> Result<Option<String>, ConsoleError> {
        Ok(self
            .pool
            .rows(&format!(
                "SELECT sealed FROM secrets WHERE deployment = {} AND name = {} \
                 AND version = {version}",
                sql_lit(dep),
                sql_lit(name)
            ))
            .await?
            .first()
            .and_then(|r| cell(r, 0).map(str::to_string)))
    }

    pub async fn deployment_exists(&self, handle: &str) -> Result<bool, ConsoleError> {
        Ok(!self
            .pool
            .rows(&format!(
                "SELECT 1 FROM deployments WHERE handle = {}",
                sql_lit(handle)
            ))
            .await?
            .is_empty())
    }

    /// Write one audit row.
    pub async fn audit(
        &self,
        dep: &str,
        actor: &str,
        action: &str,
        outcome: &str,
        detail: &str,
        now: u64,
    ) -> Result<(), ConsoleError> {
        self.pool
            .rows(&format!(
                "INSERT INTO audit (deployment, at, actor, action, outcome, detail) \
                 VALUES ({}, {now}, {}, {}, {}, {})",
                sql_lit(dep),
                sql_lit(actor),
                sql_lit(action),
                sql_lit(outcome),
                sql_lit(detail)
            ))
            .await?;
        Ok(())
    }

    /// One page of a deployment's audit log, newest first: rows before id
    /// `before` (or from the newest), whose action starts with `prefix`
    /// when one is given.
    pub async fn audit_page(
        &self,
        dep: &str,
        before: Option<u64>,
        prefix: Option<&str>,
        limit: u64,
    ) -> Result<Vec<AuditRow>, ConsoleError> {
        let mut clauses = vec![format!("deployment = {}", sql_lit(dep))];
        if let Some(b) = before {
            clauses.push(format!("id < {b}"));
        }
        if let Some(p) = prefix {
            let escaped = p
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            clauses.push(format!("action LIKE {}", sql_lit(&format!("{escaped}%"))));
        }
        Ok(self
            .pool
            .rows(&format!(
                "SELECT id, at, actor, action, outcome, detail FROM audit WHERE {} \
                 ORDER BY id DESC LIMIT {limit}",
                clauses.join(" AND ")
            ))
            .await?
            .iter()
            .map(|r| AuditRow {
                id: num(r, 0).unwrap_or(0),
                at: num(r, 1).unwrap_or(0),
                actor: cell(r, 2).unwrap_or_default().to_string(),
                action: cell(r, 3).unwrap_or_default().to_string(),
                outcome: cell(r, 4).unwrap_or_default().to_string(),
                detail: cell(r, 5).unwrap_or_default().to_string(),
            })
            .collect())
    }
}

/// One row of the console's audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRow {
    pub id: u64,
    pub at: u64,
    pub actor: String,
    pub action: String,
    pub outcome: String,
    pub detail: String,
}
