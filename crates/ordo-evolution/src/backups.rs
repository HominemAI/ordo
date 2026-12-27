//! **A record of each bundle Ordo takes** (`plan-versions.md` §2.9, owner,
//! 2026-11-29, `versions-remainders-the-build-left-with` ask 3: yes).
//!
//! Every export bundle (`std.space.export`) and every clone bundle
//! (`std.deployment.cloneOut`) leaves one row in `$backups` in the control
//! database: its digest, its kind, the tenant, the version it was taken at,
//! who took it and when. A restore (`ordo restore --record --source
//! bundle --digest <hex>`) and an import (`std.space.import`) look the
//! digest up and name the record they matched, or say there is none.
//!
//! The digest is the sha256 of the bundle's `manifest.json`: for an export
//! it is the `manifest_sha256` the export answers, and what a restore is
//! given as `--digest`.
//!
//! **What it is not.** A point-in-time backup is the deployment's own, taken
//! outside Ordo, so it has no record here and a restore from one says so.
//! The record never holds the bundle or any of its data. It names a tenant,
//! so erasing the tenant erases its rows (a `space` column, as every such
//! table has).
//!
//! `versions.restore_window` stands as it is: it says how long bundles are
//! kept, and this record does not change it.

use ordo_exec::{sql_lit, Pool, PoolError};
use serde_json::{json, Value};

/// `std.deployment.backups`: the records, newest first.
pub const BACKUPS: &str = "std.deployment.backups";

const DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$backups\" ( \
  \"seq\" bigserial PRIMARY KEY, \
  \"digest\" text NOT NULL, \
  \"kind\" text NOT NULL, \
  \"space\" text NOT NULL, \
  \"version\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"location\" text NULL, \
  \"at\" bigint NOT NULL \
); \
CREATE INDEX IF NOT EXISTS \"$backups_digest\" ON \"$backups\" (\"digest\", \"seq\")";

/// What a bundle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `std.space.export`, the owner's exit bundle.
    Export,
    /// `std.deployment.cloneOut`, a masked bundle sealed to staging.
    Clone,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Export => "export",
            Kind::Clone => "clone",
        }
    }
}

/// One bundle taken, as `$backups` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub digest: String,
    pub kind: String,
    pub space: String,
    pub version: String,
    pub actor: String,
    /// Where an export was written. A clone leaves no directory.
    pub location: Option<String>,
    pub at: u64,
}

impl Backup {
    pub fn to_json(&self) -> Value {
        json!({
            "digest": self.digest, "kind": self.kind, "space": self.space,
            "version": self.version, "actor": self.actor,
            "location": self.location, "at": self.at,
        })
    }

    /// One line a restore or an import prints for the record it matched.
    pub fn line(&self) -> String {
        format!(
            "{} bundle of {} at version {}, taken {} by {}",
            self.kind,
            self.space,
            self.version,
            crate::versions::utc_minute(self.at),
            self.actor
        )
    }
}

/// What a restore or an import says when no record matches.
pub fn none_line(digest: &str) -> String {
    format!(
        "no record of a bundle with digest {digest}: Ordo records the bundles it takes \
         (`std.deployment.backups`), and a point-in-time backup or a bundle taken elsewhere \
         has none"
    )
}

/// What a bundle's record is made of.
pub struct Taken<'a> {
    pub kind: Kind,
    pub digest: &'a str,
    pub space: &'a str,
    pub version: &'a str,
    pub actor: &'a str,
    pub location: Option<&'a str>,
    pub at: u64,
}

/// Record one bundle. Append-only.
pub async fn record(pool: &Pool, t: Taken<'_>) -> Result<(), PoolError> {
    pool.rows(DDL).await?;
    pool.rows(&format!(
        "INSERT INTO \"$backups\" \
           (\"digest\", \"kind\", \"space\", \"version\", \"actor\", \"location\", \"at\") \
         VALUES ({}, {}, {}, {}, {}, {}, {})",
        sql_lit(t.digest),
        sql_lit(t.kind.word()),
        sql_lit(t.space),
        sql_lit(t.version),
        sql_lit(t.actor),
        t.location.map(sql_lit).unwrap_or_else(|| "NULL".into()),
        t.at,
    ))
    .await?;
    Ok(())
}

fn row_of(r: Vec<Option<String>>) -> Option<Backup> {
    Some(Backup {
        digest: r.first()?.clone()?,
        kind: r.get(1)?.clone()?,
        space: r.get(2)?.clone()?,
        version: r.get(3)?.clone()?,
        actor: r.get(4)?.clone()?,
        location: r.get(5).cloned().flatten(),
        at: r.get(6)?.clone()?.parse().ok()?,
    })
}

const COLUMNS: &str =
    "\"digest\", \"kind\", \"space\", \"version\", \"actor\", \"location\", \"at\"::text";

/// The first record of a digest, or none. A bundle taken again unchanged has
/// the same digest, and the first record is the one that named it first.
pub async fn find(pool: &Pool, digest: &str) -> Result<Option<Backup>, PoolError> {
    match pool
        .rows(&format!(
            "SELECT {COLUMNS} FROM \"$backups\" WHERE \"digest\" = {} ORDER BY \"seq\" LIMIT 1",
            sql_lit(&digest.to_ascii_lowercase())
        ))
        .await
    {
        Ok(rows) => Ok(rows.into_iter().next().and_then(row_of)),
        Err(e) if e.is_missing_table() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Every record, newest first.
pub async fn list(pool: &Pool) -> Result<Vec<Backup>, PoolError> {
    match pool
        .rows(&format!(
            "SELECT {COLUMNS} FROM \"$backups\" ORDER BY \"seq\" DESC"
        ))
        .await
    {
        Ok(rows) => Ok(rows.into_iter().filter_map(row_of).collect()),
        Err(e) if e.is_missing_table() => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// The record for a bundle, as the answer of a restore or an import: the
/// digest, the record or `null`, and a line to print.
pub async fn matched(pool: &Pool, digest: &str) -> Result<Value, PoolError> {
    Ok(match find(pool, digest).await? {
        Some(b) => json!({ "digest": digest, "matched": b.to_json(), "note": b.line() }),
        None => json!({ "digest": digest, "matched": null, "note": none_line(digest) }),
    })
}

/// The one place a record fault becomes a door answer: a database fault,
/// which a caller retries.
pub fn fault(what: &str, e: &PoolError) -> ordo_api::ExecError {
    ordo_api::ExecError::of_fault(
        ordo_fault::FaultClass::Retryable,
        ordo_api::ErrorCode::SpaceUnavailable,
        format!("{what}: {e}"),
    )
    .with_words(e.words())
}

/// `std.deployment.backups`.
pub async fn execute(pool: &Pool) -> Result<Value, ordo_api::ExecError> {
    let list = list(pool)
        .await
        .map_err(|e| fault("the backup records could not be read", &e))?;
    Ok(json!({ "backups": list.iter().map(Backup::to_json).collect::<Vec<_>>() }))
}

/// The op's spec.
pub fn specs() -> Vec<ordo_api::OpSpec> {
    use ordo_api::{FieldSpec, NotSyncable, OpCost, OpKind, OpSpec, RefineTier, Syncability};
    vec![OpSpec {
        name: BACKUPS.to_string(),
        version_hash: crate::deployment_ops::PLATFORM_VERSION.to_string(),
        kind: OpKind::Read,
        params: vec![],
        output_fields: vec![FieldSpec::new("backups")],
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(NotSyncable::NoAnchor),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    }]
}
