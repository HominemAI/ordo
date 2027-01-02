//! The door out, and since 11-10a the door back in: `std.space.export`,
//! `std.space.delete` and `std.space.import`.
//!
//! `definition-language.md` §8 pins the two exit ops as **owner-only,
//! step-up gated, command-logged**. This module is the second and third of
//! those; the first is `deployment_engine`'s registration loop, which lists
//! only `Role::Owner` for these names.
//!
//! **Import is here rather than in a module of its own**, and the reason is
//! that it is the same act read backwards. It is gated identically, by
//! rows of one op family (`platform_ops/families.rs`). It resolves the same artifact. It is recorded in
//! the same stream, for the same reason. And it is the second leg of the one
//! argument the first leg was built for: `licensing.md` says a customer must
//! be able to get their data out, and a customer who cannot get it back in
//! has been given half of that. Splitting the legs across two modules would
//! have let one of them drift from the other's gate, which is the failure
//! `owner_only`'s own doc describes.
//!
//! # What "command-logged" turns out to mean, and why
//!
//! §8's word is *command-logged*, and for these two ops it cannot be taken
//! at face value. The command log records **writes to entity rows**: its
//! closed taxonomy is `Create`/`Converge`/`Delete`, and every command
//! carries an entity, a row id and a before/after image. Neither exit op is
//! a write to a row.
//!
//! - **Export mutates nothing.** Forging a `Converge` with equal images to
//!   record a read would put a lie in the chain — and the chain's whole
//!   value is that a reader may take what it says literally. A revert of
//!   that command would be a revert of nothing.
//! - **Deletion destroys the chain.** A final group appended to a log that
//!   is deleted in the same act records nothing, and a log that survives
//!   its space is a space that was not deleted.
//!
//! So both are recorded in the **security-event stream**, as
//! `EventKind::CustodyAction` — beside epoch rotation, epoch destruction and
//! custody conversion, which are the acts these two are actually siblings
//! of. (Break-glass will join them when it is built as the grant-gated
//! operation the owner ruled — corpus-rulings.md, 2026-09-07.) The spine
//! has two halves, and the exit ops belong
//! to the half that records *decisions about a space* rather than *changes
//! to its rows*. The requirement §8 is making — **the owner cannot do this
//! without leaving a record** — is met, and met by the half of the spine
//! that can outlive the space.
//!
//! The record is written at **space scope** for export and for deletion
//! alike. For deletion that is deliberate and only works because
//! `ordo_exec::erase::RETAINED` keeps the security stream: the one record
//! that must outlive a space is the record that it was deleted.
//!
//! # Idempotency
//!
//! `PlatformExecutor` does not carry the durable [`ReplayLease`] into these
//! handlers, and that is stated rather than hidden. It is tolerable here
//! and would not be for a domain write, because **both ops are idempotent
//! by construction**: an export is a pure function of state (re-running
//! writes a byte-identical bundle to a new directory), and an erasure of an
//! already-erased space destroys nothing that is there and deletes no rows
//! that remain. A crash between reservation and response therefore costs a
//! duplicate bundle at worst. The in-memory replay cache still makes a
//! retry verbatim; what is skipped is the `$replay` journal, and closing
//! that gap is platform-op work rather than exit-op work.

use std::path::PathBuf;
use std::sync::Arc;

use crate::settings_declared::ERASED_FINISH;
use crate::versions::{self as registry, RestorePin as registry_pin, Versions};
use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::cadence::LogPolicy;
use ordo_exec::erase::{self, EraseRefusal};
use ordo_exec::export::{self, DirectoryBundle, ExportError, SealedMode};
use ordo_exec::route::PoolResolver;
use ordo_exec::Pool;
use serde_json::json;

/// `std.space.export` — the whole space as a bundle on disk.
pub const EXPORT: &str = "std.space.export";
/// `std.space.delete` — crypto-erasure, then the rows.
pub const DELETE: &str = "std.space.delete";
/// `std.space.import` — a staged bundle loaded through the write protocol.
///
/// **The door is what makes this callable at all.** `ordo_exec::import`
/// has been built since 11-10a and nothing in any shipped binary could
/// reach it: the CLI has no custody selection surface, and an import that
/// cannot seal cannot write a sealed field (17y finding 1). The deployment
/// holds custody, so the act belongs on this side of the wire, which is
/// also the 2026-09-20 ruling for every operator act.
pub const IMPORT: &str = "std.space.import";

ordo_api::op_enum! {
    /// Every exit op.
    enum ExitOp {
        Export => EXPORT,
        Import => IMPORT,
        Delete => DELETE,
    }
}

/// Everything the exit ops need that the access engine does not have.
///
/// Optional on [`crate::platform_ops::PlatformOps`] for the reason its
/// module doc gives about the grant registry, applied once more: a
/// deployment either wires this and registers the two specs, or wires
/// neither. There is no third state in which the ops are callable and
/// answer partially — a `std.space.export` that returned an empty bundle
/// because nobody configured a directory would be the worst possible
/// answer to give an owner who is leaving.
pub struct ExitOps {
    /// The control database, where the artifact registry is. The registry
    /// is about the deployment rather than any one space, so it does not
    /// move when a space does.
    pub pool: Pool,
    /// Which database a space's rows are in. Export reads them and deletion
    /// erases them, so both go where the space is rather than where the
    /// registry is; with nothing attached the two are one database and the
    /// distinction costs nothing. A deployment hands over the resolver its
    /// op path holds (`Spaces::pools`), so the rows exported are the rows
    /// the space's requests read.
    pub pools: Arc<dyn PoolResolver>,
    pub keys: Arc<dyn KeyProvider>,
    /// The log policy whose `undoHorizon` the deletion discloses.
    pub policy: LogPolicy,
    /// Where bundles are written. One sub-directory per export; see
    /// [`ExitOps::bundle_dir`].
    pub bundles: PathBuf,
    /// Where staged bundles are **read** from, for `std.space.import`.
    ///
    /// A second root rather than the one above, and the reason is
    /// disclosure. Exports land under `<bundles>/<space>/<n>`, so letting an
    /// import name a path inside that tree would mean the caller naming
    /// another space's directory: on a hosted deployment that is a tenant
    /// reading which other tenants have exported, and the traversal surface
    /// is the caller's to probe. Under this root an operator stages a bundle
    /// in the **destination space's** own directory, and the caller names
    /// only the bundle: see [`ExitOps::staged`] for why that component is an
    /// authorization boundary rather than a layout.
    ///
    /// `None` is *this deployment does not serve imports*, and then the spec
    /// is not registered, on the same no-third-state rule as the struct
    /// itself: an import op that answered "no directory is configured"
    /// would be an op that exists and cannot work.
    pub imports: Option<PathBuf>,
    /// The blob door the op path holds, so an import's attachments take the
    /// **one** upload path (`plan-blob-chain.md` C1–C8, asserted against the
    /// workspace's source by `tests/upload_seam.rs`).
    ///
    /// Distinct from [`ExitOps::blobs`], which is the sealing pipeline that
    /// export reads and erasure sweeps through. An import does not read or
    /// sweep objects, it *uploads* them, and the only thing that may mint an
    /// upload is the door. `None` here is what
    /// `ordo_exec::import::ImportRequest::blobs: None` means: no blob tier
    /// is wired, and a bundle carrying objects is refused by name rather
    /// than loaded without its files.
    pub door: Option<Arc<dyn ordo_exec::import::BlobDoor>>,
    /// The security-event stream both ops record into. `None` in an
    /// embedding with no stream — and then the record is the one thing
    /// missing, so a deployment that means to serve these should have one.
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
    /// The blob pipeline, when the deployment serves blobs.
    ///
    /// `None` is *no blob tier is wired*, which the export manifest states
    /// as such — distinct from a schema with no blob fields, which is a
    /// different fact and reads the same way if nobody says which. The
    /// deletion needs it for the same reason: crypto-erasure would leave a
    /// space's objects unopenable but still listable, and an object's
    /// existence and size are observable without any key.
    pub blobs: Option<Arc<ordo_blob::BlobPipeline>>,
    /// Which store a space's bytes are in. Held beside the pipeline
    /// because erasure deletes through the resolver rather than through a
    /// single store — a space with a BYO bucket is erased in its own
    /// bucket, or it is not erased.
    pub stores: Option<Arc<dyn ordo_blob::StoreResolver>>,
    /// Ends a deleted tenant's own database once its erasure is done
    /// (`crate::tenant_erased`). `None` is an embedding that drops nothing:
    /// the database stays, as before the ruling of 2026-11-30.
    pub finish: Option<Arc<crate::tenant_erased::Finisher>>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl ExitOps {
    /// The database `space`'s rows are in.
    async fn space_pool(&self, space: &SpaceId) -> Result<Pool, ExecError> {
        self.pools
            .resolve(space)
            .await
            .map_err(|e| store_fault("the space's database", e.class(), &e))
    }

    /// **The version `space` is served**: the one it is pinned to, or the
    /// active version for a space with no pin (`plan-versions.md` §1.3).
    ///
    /// The deployment's own space has a pin too (`$own_pin`): a step run on
    /// its database moves it before the activation.
    ///
    /// The tenant's own version and never the active one: a tenant pinned
    /// to an older version holds rows of that version's shape, and reading
    /// them with the active version's columns fails on a column its
    /// database never had (Reported fix, 2026-11-24).
    async fn stored_for(&self, space: &str) -> Result<registry::Artifact, ExecError> {
        let v = Versions::on(&self.pool);
        let pinned = v
            .served_pin(space)
            .await
            .map_err(|e| store_fault("the tenant's pin", e.class(), &e))?;
        let stored = match pinned {
            Some((version, _)) => v
                .get(&version)
                .await
                .map_err(|e| store_fault("the artifact registry", e.class(), &e))?,
            None => v
                .active()
                .await
                .map_err(|e| store_fault("the artifact registry", e.class(), &e))?,
        };
        stored.ok_or_else(|| {
            ExecError::internal(
                "this deployment has no active artifact, so there is no schema to \
                 read this space with — run `ordo apply` against this database",
            )
        })
    }

    /// The space's version ([`ExitOps::stored_for`]), and the program
    /// compiled from its own stored source.
    ///
    /// Compiled here rather than borrowed from the live `Deployment`, and
    /// the difference matters: the bundle ships `artifact.json` and
    /// `schema.sql` as *this artifact's stored bytes*, so the schema that
    /// decides which columns to read must be the one those bytes describe.
    /// Reading the serving deployment's schema instead would be right
    /// almost always and wrong exactly during a swap, which is the moment
    /// nobody would be watching.
    async fn deployed(
        &self,
        space: &str,
    ) -> Result<(registry::Artifact, ordo_schema::Schema), ExecError> {
        let stored = self.stored_for(space).await?;
        let fixture = crate::Fixture::from_source(&stored.source, "").map_err(|e| {
            ExecError::internal(format!(
                "version `{}` no longer compiles under this binary, so its shape cannot \
                 be read: {e}",
                stored.version
            ))
        })?;
        Ok((stored, fixture.schema))
    }

    /// One stored version's **whole** program, bound to one space and to
    /// this deployment's custody.
    ///
    /// [`ExitOps::deployed`] keeps only the schema, because export reads
    /// columns and needs nothing else. An import writes through the Stage-5
    /// protocol, which seals, digests and mints handles through
    /// `Fixture::keys`, so the two assignments `deploy::verify_candidate`
    /// makes are made here too and for the same stated reason (R2a, ruled
    /// 2026-09-07): `Fixture::compile_source` mints a `TestProvider` over
    /// the conformance space, because a compiler has no business deciding
    /// whose keys a program seals under. Threading custody into the
    /// `Executor` alone would cover the read path and leave every seal this
    /// import writes under a key that is a constant in this repository.
    ///
    /// Tenancy first, then custody, in that order, so which of the two
    /// carries across cannot silently matter.
    fn fixture_of(
        &self,
        stored: &registry::Artifact,
        space: &str,
    ) -> Result<Arc<crate::Fixture>, ExecError> {
        let compiled = crate::Fixture::from_source(&stored.source, "").map_err(|e| {
            ExecError::internal(format!(
                "version `{}` no longer compiles under this binary, so nothing can be \
                 imported against it: {e}",
                stored.version
            ))
        })?;
        let mut fixture = compiled.in_space(space);
        fixture.keys = self.keys.clone();
        Ok(Arc::new(fixture))
    }

    /// **The version an import writes under** (`plan-versions.md` §2.9,
    /// V2), and the pin it moved, if any.
    ///
    /// A bundle exported on the version the space is served loads as it
    /// always did. One exported on another version X:
    ///
    /// - X stored, not revoked, served and not below `versions.minimum`,
    ///   the space holds no rows but this import's own, and its database is
    ///   the shape of X, its amounts at X's places: the
    ///   space is pinned to X, cause `restore`, before a row is written,
    ///   and the rows load under X. It serves X and moves on like any
    ///   tenant behind. A resumed import finds the pin on X already.
    /// - X not stored: refused, naming the version.
    /// - X revoked, not served or below the minimum: refused, naming the
    ///   fix. An import writes through the door's protocol, so a tenant
    ///   held closed could not take its rows.
    /// - Newer than every stored version, or another domain: left to
    ///   `import_space`, which refuses it as `artifact_mismatch`.
    async fn import_version(
        &self,
        space: &str,
        dir: &std::path::Path,
        pool: &Pool,
        caller: &str,
    ) -> Result<(registry::Artifact, Option<serde_json::Value>), ExecError> {
        let current = self.stored_for(space).await?;
        // An unreadable manifest is `import_space`'s to refuse, by name.
        let wanted = std::fs::read(dir.join("manifest.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|m| m["artifact"]["version"].as_str().map(str::to_string));
        let Some(wanted) = wanted else {
            return Ok((current, None));
        };
        if wanted == current.version {
            return Ok((current, None));
        }
        let v = Versions::on(&self.pool);
        match v.restore_check(space, &wanted).await {
            Ok(registry_pin::Held { why, .. }) => {
                return Err(import_refused(format!(
                    "version_not_served: the bundle was exported from {wanted}, and this \
                     space cannot be pinned to it now: {why}. Nothing was written"
                )))
            }
            Ok(_) => {}
            // Newer than every version, or a space with no pin to move:
            // the import's own version check refuses it.
            Err(registry::VersionRefusal::RestoreNotStored { newer: true, .. }) => {
                return Ok((current, None))
            }
            Err(registry::VersionRefusal::NoTenant { .. }) => {
                self.refuse_own_places(space, pool, &wanted, &current)
                    .await?;
                return Ok((current, None));
            }
            Err(registry::VersionRefusal::RestoreNotStored { stored, .. }) => {
                return Err(import_refused(format!(
                    "version_not_stored: the bundle was exported from {wanted}, which this \
                     deployment does not store (stored: {}). Bring it here first (`ordo \
                     promote {wanted}`, or `ordo apply` its source), then import again. \
                     Nothing was written",
                    stored.join(", ")
                )))
            }
            Err(e) => return Err(store_fault("the tenant's pin", e.class(), &e)),
        }
        let stored = v
            .get(&wanted)
            .await
            .map_err(|e| store_fault("the artifact registry", e.class(), &e))?
            .ok_or_else(|| import_refused(format!("version_not_stored: {wanted} is not stored")))?;
        let schema = crate::Fixture::from_source(&stored.source, "")
            .map_err(|e| {
                ExecError::internal(format!("version `{wanted}` does not compile here: {e}"))
            })?
            .schema;
        let restore = Restore {
            space,
            pool,
            schema: &schema,
            wanted: &wanted,
            current: &current,
        };
        // **Empty first.** The pin moves before a row is written, so a
        // space that holds rows is refused while nothing has moved.
        refuse_unless_empty(&restore).await?;
        // **The database takes X's rows.** The question `Spaces::fits` asks
        // before it serves a tenant on a version that is not active.
        refuse_unless_fits(&restore).await?;
        let pin = v
            .restore_pin(space, &wanted, caller, (self.now)())
            .await
            .map_err(|e| e.to_exec_error("the space was not pinned to the bundle's version"))?;
        let moved = match pin {
            registry_pin::Pinned { change } => Some(json!({
                "from": change.from, "to": change.to, "epoch": change.epoch,
                "cause": change.cause,
            })),
            _ => None,
        };
        Ok((stored, moved))
    }
}

impl ExitOps {
    /// A bundle of `wanted` into the deployment's own space, whose amounts a
    /// step converted since: refused with the step that converts them back.
    /// Any other difference is the import's own version check to refuse.
    async fn refuse_own_places(
        &self,
        space: &str,
        pool: &Pool,
        wanted: &str,
        current: &registry::Artifact,
    ) -> Result<(), ExecError> {
        let stored = Versions::on(&self.pool)
            .get(wanted)
            .await
            .map_err(|e| store_fault("the artifact registry", e.class(), &e))?;
        let Some(f) = stored.and_then(|a| crate::Fixture::from_source(&a.source, "").ok()) else {
            return Ok(());
        };
        refuse_other_places(space, pool, &f.schema, wanted, current, true).await
    }
}

/// Refused while the space's amounts are at other places than `wanted`
/// declares, which the shape does not say.
async fn refuse_other_places(
    space: &str,
    pool: &Pool,
    schema: &ordo_schema::Schema,
    wanted: &str,
    current: &registry::Artifact,
    own: bool,
) -> Result<(), ExecError> {
    let held = ordo_exec::migrate::held_places(pool)
        .await
        .map_err(|e| store_fault("the space's database", e.class(), &e))?;
    match step_back(space, &current.version, wanted, schema, &held, own) {
        None => Ok(()),
        Some(back) => Err(import_refused(format!(
            "version_unfit: the bundle was exported from {wanted}, and this space's amounts are \
             at {}'s places. The deployment owner moves the space back first: {back}. Then send \
             the same bundle under the same name. Nothing was written",
            current.version
        ))),
    }
}

/// What an import onto another version is checked against: the space, its
/// database, the bundle's version and its schema, and the version the space
/// is served now.
#[derive(Clone, Copy)]
struct Restore<'a> {
    space: &'a str,
    pool: &'a Pool,
    schema: &'a ordo_schema::Schema,
    wanted: &'a str,
    current: &'a registry::Artifact,
}

/// Refused while the space holds a row of any of the bundle version's
/// entities.
async fn refuse_unless_empty(restore: &Restore<'_>) -> Result<(), ExecError> {
    let Restore {
        space,
        pool,
        schema,
        wanted,
        current,
    } = *restore;
    for e in schema.entities.iter().filter(|e| !e.platform) {
        if !pool
            .table_exists_in(pool.schema(), &e.name)
            .await
            .map_err(|e| store_fault("the space's database", e.class(), &e))?
        {
            continue;
        }
        let rows = pool
            .rows(&format!(
                "SELECT count(*) FROM \"{}\" WHERE \"$space\" = {}",
                e.name,
                ordo_exec::sql_lit(space)
            ))
            .await
            .map_err(|e| store_fault("the space's database", e.class(), &e))?;
        let n: i64 = rows
            .first()
            .and_then(|r| r.first().cloned().flatten())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        if n > 0 {
            return Err(import_refused(format!(
                "space_not_empty: the bundle was exported from {wanted} and this space is \
                     served {}; it holds {n} `{}` row(s), and an import onto another version \
                     goes only into an empty space. Nothing was written",
                current.version, e.name
            )));
        }
    }
    Ok(())
}

/// Refused unless the space's database is the bundle version's shape.
async fn refuse_unless_fits(restore: &Restore<'_>) -> Result<(), ExecError> {
    let Restore {
        space,
        pool,
        schema,
        wanted,
        current,
    } = *restore;
    refuse_other_places(space, pool, schema, wanted, current, false).await?;
    let shape = ordo_exec::migrate::live_shape(pool, pool.schema())
        .await
        .map_err(|e| store_fault("the space's database", e.class(), &e))?;
    let changes = ordo_schema::diff(&shape, None, schema);
    // A field a later version made optional (B6) takes the bundle's rows.
    if let Some(first) = changes.iter().find(|c| !shape.gave_up(c)) {
        return Err(import_refused(format!(
            "version_unfit: the bundle was exported from {wanted}, and this space's \
                 database is not that version's shape ({first}). Restore it as a database \
                 instead (`ordo restore --record --tenant`), or export it again from a \
                 tenant on {}. Nothing was written",
            current.version
        )));
    }
    Ok(())
}

impl ExitOps {
    /// A fresh directory for one bundle: `<root>/<space>/<n>`, numbered
    /// from the directories already there.
    ///
    /// Never reused and never overwritten. Two exports of one unchanged
    /// space produce byte-identical bundles, so overwriting would be
    /// harmless in the common case and catastrophic in the one where the
    /// space *did* change and somebody was still reading the old bundle.
    fn bundle_dir(&self, space: &str) -> Result<PathBuf, ExecError> {
        // The space id comes from the door's bound space, never from a
        // request body — but it becomes a path component, so it is checked
        // rather than trusted. A space id is minted, not authored.
        if space.is_empty()
            || !space
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(ExecError::internal(
                "the bound space id is not a name that can be a directory",
            ));
        }
        let root = self.bundles.join(space);
        std::fs::create_dir_all(&root).map_err(|e| bundle_dir_fault(&root, e))?;
        let used: usize = std::fs::read_dir(&root)
            .map_err(|e| bundle_dir_fault(&root, e))?
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().to_string_lossy().parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        let dir = root.join(format!("{:04}", used + 1));
        std::fs::create_dir(&dir).map_err(|e| bundle_dir_fault(&dir, e))?;
        Ok(dir)
    }

    fn record(&self, space: &str, caller: &str, op: &str, action: &str, correlation: &str) {
        let Some(stream) = &self.stream else {
            return;
        };
        stream.observe(
            ordo_secevent::Observation {
                // Space scope, for both ops. The owner's own stream is
                // where an act on the owner's own space belongs — and for
                // the deletion it survives, because `erase::RETAINED`
                // keeps it.
                space: Some(ordo_commandlog::SpaceId(space.to_string())),
                subject: ordo_secevent::Subject::member(caller),
                op: op.to_string(),
                kind: ordo_secevent::EventKind::CustodyAction {
                    action: action.to_string(),
                },
                at: ordo_commandlog::Timestamp((self.now)()),
                correlation: ordo_secevent::correlation::adopt(correlation),
            },
            // The caller is the space's owner: a membership, by definition
            // of who reaches these ops at all.
            ordo_secevent::Relationship::Member,
        );
    }

    /// Run one of this module's ops.
    pub async fn execute(
        &self,
        name: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let op = ExitOp::named(name)
            .ok_or_else(|| ExecError::internal(format!("`{name}` is not an exit op")))?;
        match op {
            ExitOp::Export => self.export(space, bound, caller).await,
            ExitOp::Import => self.import(space, bound, caller).await,
            ExitOp::Delete => self.delete(space, bound, caller).await,
        }
    }

    /// `std.space.export`.
    pub async fn export(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        // The one knob, and it is a bool so that a typo is the DOOR's
        // refusal rather than this handler's — see the spec's comment on
        // the parameter. Absent, or false, is the disclosure
        // `migration.md` §6 describes: opened under the owner's authority.
        // Ciphertext is the honest answer for a space whose keys this
        // deployment does not hold, and for one whose epochs are destroyed.
        let sealed = match bound.0.get("ciphertext").and_then(|v| v.as_bool()) {
            Some(true) => SealedMode::Ciphertext,
            _ => SealedMode::Open,
        };

        let (artifact, schema) = self.deployed(space).await?;
        let sid = SpaceId(space.to_string());
        let correlation = format!("exp_{space}_{}", artifact.version);
        let dir = self.bundle_dir(space)?;
        let mut sink = DirectoryBundle::new(&dir);
        let pool = self.space_pool(&sid).await?;

        let report = export::export_space(
            &pool,
            &export::ExportRequest {
                space: &sid,
                schema: &schema,
                artifact: &artifact,
                keys: self.keys.as_ref(),
                blobs: self.blobs.as_deref(),
                sealed,
                correlation: &correlation,
            },
            &mut sink,
        )
        .await
        .map_err(export_refusal)?;

        // Recorded on success only. A refused export disclosed nothing, and
        // recording it as a disclosure would put a false total-disclosure
        // event in the owner's own stream.
        self.record(space, caller, EXPORT, "space_exported", &correlation);
        // The bundle's record (§2.9): a restore or an import of it names it.
        // Written after the bundle, so a fault here is a retry that leaves a
        // second directory with the same digest.
        crate::backups::record(
            &self.pool,
            crate::backups::Taken {
                kind: crate::backups::Kind::Export,
                digest: &report.manifest_sha256,
                space,
                version: &report.version,
                actor: caller,
                location: Some(&dir.display().to_string()),
                at: (self.now)(),
            },
        )
        .await
        .map_err(|e| {
            crate::backups::fault(
                "the bundle was written but its record was not (export again to retry)",
                &e,
            )
        })?;

        Ok(ExecResult {
            position: None,
            rows: vec![json!({
                "space": report.space,
                "version": report.version,
                "sealed": report.sealed,
                "bundle": bundle_name(&dir),
                "members": report.members,
                "entities": report.entities.iter().map(|(n, c)| json!({
                    "entity": n, "rows": c,
                })).collect::<Vec<_>>(),
                "rows": report.rows(),
                "logGroups": report.log_groups,
                "manifest_sha256": report.manifest_sha256,
            })],
            next_cursor: None,
        })
    }

    /// A staged bundle's directory: `<root>/<destination space>/<bundle>`.
    ///
    /// **The space in the path is an authorization boundary, not a tidy
    /// layout.** Without it, one staging root would be a shared one: an
    /// operator who stages a tenant's bundle so that tenant can reload it
    /// would have made it importable by *every* other tenant's owner, each
    /// of whom is the owner of their own space and passes every gate this op
    /// has. They would then hold the whole of somebody else's space,
    /// opened, in a space whose keys they control. With the space in the
    /// path, a bundle staged under one space's directory cannot be named by
    /// any other caller, because the caller does not supply that component:
    /// the door does, from the space it bound.
    ///
    /// **One refusal for a name that is not a plain name and for a name
    /// nothing is standing under**, deliberately not two, on the same
    /// argument `bucket_refused`'s allowlist makes: a caller who can tell
    /// "no such bundle" from "that is not a legal name" can map the staging
    /// directory one guess at a time, and what an operator has staged is the
    /// operator's business.
    ///
    /// The alphabet is the one [`ExitOps::bundle_dir`] already trusts for a
    /// space id, applied to both components: ASCII alphanumerics, `_` and
    /// `-`. No `.` at all, so `..` is unspellable rather than filtered, and
    /// the resolved path is therefore always exactly two directories under
    /// the root.
    fn staged(
        &self,
        root: &std::path::Path,
        space: &str,
        bundle: &str,
    ) -> Result<PathBuf, ExecError> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        let legal = plain(bundle) && plain(space);
        let dir = root.join(space).join(bundle);
        if !legal || !dir.is_dir() {
            return Err(import_refused(
                "bundle_unknown: no bundle of that name is staged for import".to_string(),
            ));
        }
        Ok(dir)
    }

    /// The people map staged beside a bundle, as
    /// `<root>/<space>/<bundle>.people`.
    ///
    /// **Beside the bundle and not inside it**, for two reasons that both
    /// matter. The bundle's manifest carries a digest per member and the
    /// importer refuses a member the manifest does not describe, so a file
    /// added inside would make the bundle incomplete. And the map is *not*
    /// part of the export: it is the operator's statement about who the
    /// people in the destination are, and the same bundle honestly takes a
    /// different map in a different destination.
    ///
    /// A JSON object, source member id to destination member id. Absent is
    /// **no map**, which is the behaviour before the map existed: the first
    /// row naming a person is refused and nothing is written. That is a
    /// deliberate default rather than an oversight, because the alternative
    /// to a map the operator wrote is a guess about authorship.
    fn people_for(
        &self,
        root: &std::path::Path,
        space: &str,
        bundle: &str,
    ) -> Result<Vec<(String, String)>, ExecError> {
        let path = root.join(space).join(format!("{bundle}.people"));
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            // Any read failure is *no map*, including a permission error, and
            // that is safe in the one direction that counts: without a map
            // the import refuses rather than attributing rows to anybody.
            Err(_) => return Ok(Vec::new()),
        };
        let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            import_refused(format!(
                "people_unreadable: `{bundle}.people` is not JSON ({e}). It is an object \
                     of source member id to destination member id"
            ))
        })?;
        let object = parsed.as_object().ok_or_else(|| {
            import_refused(format!(
                "people_unreadable: `{bundle}.people` is JSON but not an object of source \
                     member id to destination member id"
            ))
        })?;
        let mut out = Vec::with_capacity(object.len());
        for (source, destination) in object {
            let destination = destination.as_str().ok_or_else(|| {
                import_refused(format!(
                    "people_unreadable: `{bundle}.people` maps `{source}` to something \
                         that is not a member id"
                ))
            })?;
            out.push((source.clone(), destination.to_string()));
        }
        Ok(out)
    }

    /// `std.space.import`.
    ///
    /// The half of the trust argument that has had an engine and no caller
    /// since 11-10a. Every property of a loaded row is inherited from the
    /// write protocol rather than restated here: the seals, the blind
    /// indexes, the guards, the ids, the images and the chain. What this
    /// function decides is *which* bundle, *whose* custody and *which*
    /// space, and then it gets out of the way.
    pub async fn import(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        // Not `import_refused`: a deployment that registered this op and
        // wired no directory is misconfigured, which is nothing the caller
        // can repair by changing the request. The registration invariant
        // means this is unreachable, and it is written rather than
        // `unwrap`ed because "unreachable" is a claim about wiring that a
        // future embedding can falsify.
        let Some(root) = self.imports.as_ref() else {
            return Err(ExecError::internal(
                "this deployment registered `std.space.import` and configured no staging \
                 directory, so there is nowhere for a bundle to be",
            ));
        };
        let bundle = bound
            .0
            .get("bundle")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let name = import_name(bound)?;
        let dir = self.staged(root, space, bundle)?;
        let came_from = self.came_from(&dir).await?;
        let people = self.people_for(root, space, bundle)?;

        let sid = SpaceId(space.to_string());
        let pool = self.space_pool(&sid).await?;
        let (artifact, pinned) = self.import_version(space, &dir, &pool, caller).await?;
        let fixture = self.fixture_of(&artifact, space)?;
        // The rows go in under the pin the version was read from. Any move
        // of the space fences this handle once a node writes under it.
        let stopped = Stopped {
            space,
            name,
            version: &artifact.version,
            schema: &fixture.schema,
            pool: &pool,
        };
        let handle = Versions::on(&self.pool)
            .handle_of(&pool, &sid, &artifact.version)
            .await;
        let handle = match handle {
            Ok(h) => h,
            Err(registry::VersionRefusal::Store(p)) if pin_moved(&p) => {
                return Err(self.import_stopped(stopped).await)
            }
            Err(e) => return Err(store_fault("the tenant's pin", e.class(), &e)),
        };
        let exec = ordo_exec::Executor {
            pool: handle,
            schema: fixture.schema.clone(),
            registry: fixture.registry.clone(),
            keys: self.keys.clone(),
            space: sid.clone(),
        };
        // Deterministic in the import's name, so a resumed import's custody
        // audit and key-release records read as one act rather than as one
        // per attempt. The same property `ImportObject::correlation` states
        // for an object.
        let correlation = format!("imp_{space}_{name}");
        let source = ordo_exec::import::DirectorySource::new(&dir);

        let report = ordo_exec::import::import_space(
            &exec,
            &ordo_exec::import::ImportRequest {
                name,
                fixture: fixture.clone(),
                artifact: &artifact,
                caller,
                batch: ordo_exec::import::BATCH,
                people: &people,
                blobs: self.door.as_deref(),
            },
            &source,
        )
        .await;
        let report = match report {
            Ok(r) => r,
            Err(ordo_exec::import::ImportError::Store(p)) if pin_moved(&p) => {
                return Err(self.import_stopped(stopped).await)
            }
            Err(e) => return Err(import_refusal(e)),
        };

        // Recorded on success only, on `export`'s reasoning read the other
        // way round. An export that refused disclosed nothing; an import
        // that refused **wrote nothing**, and the rows a partial import did
        // write are already in the chain as the commands that wrote them.
        // What this adds is the fact the chain cannot carry: that an owner
        // authorised a bulk load out of a foreign bundle, which otherwise
        // reads in the log as ordinary traffic from one principal.
        self.record(space, caller, IMPORT, "space_imported", &correlation);

        Ok(imported_answer(&report, bundle, pinned, came_from))
    }

    /// The record of the bundle taken here, by its manifest's digest.
    async fn came_from(&self, dir: &std::path::Path) -> Result<serde_json::Value, ExecError> {
        let came_from = match std::fs::read(dir.join("manifest.json")) {
            Ok(bytes) => {
                let digest = export::bundle_digest(&bytes);
                crate::backups::matched(&self.pool, &digest)
                    .await
                    .map_err(|e| {
                        crate::backups::fault("the backup records could not be read", &e)
                    })?
            }
            // An unreadable manifest is `import_space`'s to refuse, by name.
            Err(_) => serde_json::Value::Null,
        };
        Ok(came_from)
    }

    /// `std.space.delete`.
    pub async fn delete(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let confirm = bound
            .0
            .get("confirm")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let (_, schema) = self.deployed(space).await?;
        let sid = SpaceId(space.to_string());
        let now = (self.now)();

        // The blob store rides into `erase_space` rather than being swept
        // here afterwards, because **the ordering is the argument** and
        // that function is where the erasure's ordering lives: after the
        // confirmation and consumer gates, before `delete_rows` truncates
        // `$blobref` — which IS the list of objects to delete. See the
        // block comment at the deletion site for both halves.
        //
        // `None` is a deployment with no blob tier, and the answer says
        // which of the two that was: "there are none" and "we did not
        // look" are different facts that read identically if nobody states
        // one.
        let pool = self.space_pool(&sid).await?;
        let registered = self.registered(space).await?;
        let erased = erase::erase_space(
            &pool,
            &sid,
            &schema,
            self.keys.as_ref(),
            &self.policy,
            now,
            confirm,
            self.stores.as_deref(),
            self.announce_erased(space),
        )
        .await
        .map_err(erase_refusal)?;

        let marked = self.mark_registry_deleted(space, &registered, now).await;
        // The calling spaces the space let in go with it
        // (`plan-federation-service-spaces.md` 3). A failure refuses
        // nothing: the erasure stands, and the door refuses a call to an
        // erased space whatever its list says.
        if let Err(e) = crate::space_grantees::forget(&self.pool, space).await {
            eprintln!("space {space}: erased, and its grantee list was not deleted ({e})");
        }
        // Where its attestations went, and what waited to go there. What a
        // failure leaves, `tenant_erased::DeletedFinisher` removes, as it
        // drops a database that is left.
        let left = ordo_exec::webhook::forget(&self.pool, &ordo_commandlog::SpaceId(space.into()))
            .await
            .err();
        if let Some(e) = &left {
            eprintln!(
                "space {space}: erased, and its attestation destination was not deleted yet ({e})"
            );
        }

        self.record(
            space,
            caller,
            DELETE,
            "space_erased",
            &format!("del_{space}_{now}"),
        );
        // Again, now that the rows are gone too: each door is rebuilt without
        // the space's members.
        self.announce_erased(space).await;
        let database = self.drop_erased_database(space, &registered, now).await;
        // D-S5: objects left in a bucket the tenant owns are recorded
        // beside the erasure itself, one entry per bucket. What it says is
        // Ordo's own act: these were not deleted, and the keys that open
        // them were destroyed. It never says the bytes are gone.
        for left in &erased.objects_left {
            self.record(
                space,
                caller,
                DELETE,
                &left.action(),
                &format!("del_{space}_{now}"),
            );
        }

        // The finisher removes it, and a space the registry does not list as
        // deleted can meanwhile be made again under the same id. The caller
        // can send nothing more about this one: its keys and its members are
        // gone, so the door answers them as for a space that never was. That
        // is why a busy database is not answered as one here: it would say to
        // send the call again.
        match left {
            Some(_) if !marked => Err(ExecError::new(
                ErrorCode::Internal,
                format!(
                    "the space is erased, and there is nothing to send again. Its attestation \
                     destination could not be removed yet, and this server tries again every \
                     {} s ({}). Before you use this id for a new space, wait for \
                     `deleted-tenant-destination-removed {space}` in the deployment's security \
                     events. The server log has the cause",
                    ERASED_FINISH.checked(),
                    ERASED_FINISH.name
                ),
            )
            .with_words(ordo_fault::Words::Own)),
            _ => Ok(deleted_answer(erased, database)),
        }
    }

    /// The registry row as it stands before the erasure, which may sweep
    /// it (`tenants::mark_deleted` says when). `None` for a space this
    /// deployment never minted, such as one an operator named.
    /// A deployment with no registry table has nothing to mark.
    async fn registered(&self, space: &str) -> Result<Option<crate::tenants::Tenant>, ExecError> {
        let registered = match crate::tenants::lookup(&self.pool, space).await {
            Ok(t) => t,
            Err(e) if e.is_missing_table() => None,
            Err(e) => return Err(store_fault("the tenant registry", e.class(), &e)),
        };
        Ok(registered)
    }

    /// The registry says `deleted` (`plan-tenant-pause.md` §2), so every
    /// listing shows it as deleted and nothing that walks live tenants
    /// reaches it. The row stays: the id stays taken, and the deployment
    /// keeps the record that it was deleted. A failed write refuses
    /// nothing, as the announcement below: the erasure is done, and the
    /// keys being gone already keeps the tenant from being served. Answers
    /// whether the registry lists it as deleted.
    async fn mark_registry_deleted(
        &self,
        space: &str,
        registered: &Option<crate::tenants::Tenant>,
        now: u64,
    ) -> bool {
        let Some(before) = registered else {
            return false;
        };
        match crate::tenants::mark_deleted(&self.pool, before, now).await {
            Ok(_) => true,
            Err(e) => {
                eprintln!(
                    "space {space}: erased, and the registry could not be marked deleted ({e}); \
                     it still lists the tenant as {}",
                    before.state.as_str()
                );
                false
            }
        }
    }

    /// Tell every replica, as a pause is told (PR 59 finding). Each
    /// forgets the keys it holds of this space and rebuilds its door for
    /// it, so none goes on serving the space or running its routines
    /// until its next access refresh. Said as soon as the keys are gone, so
    /// it holds for a deletion that then stops halfway too. A failed announcement refuses
    /// nothing: the erasure is done, and the other replicas follow at
    /// their refresh.
    async fn announce_erased(&self, space: &str) {
        if let Err(e) = crate::deploy::announce_members(&self.pool, space).await {
            eprintln!(
                "space {space}: erased, and the announcement to the other replicas failed ({e}); \
                 they follow at their next access refresh"
            );
        }
    }

    /// The tenant's own database is dropped, since nothing in it can be
    /// read (owner, 2026-11-30). A failure undoes nothing: the erasure
    /// stands, and `tenant_erased::DeletedFinisher` tries again. What
    /// became of it, in the answer's words.
    async fn drop_erased_database(
        &self,
        space: &str,
        registered: &Option<crate::tenants::Tenant>,
        now: u64,
    ) -> String {
        match (&self.finish, registered) {
            (Some(f), Some(_)) => match f.finish(space, now).await {
                Ok(done) => format!("{done:?}"),
                Err(e) => {
                    eprintln!(
                        "space {space}: erased, and its database was not dropped yet ({e}); \
                         it is tried again by the deleted-tenant sweep"
                    );
                    "not dropped yet; tried again".to_string()
                }
            },
            _ => "not dropped".to_string(),
        }
    }
}

/// `std.space.delete`'s answer: what the erasure did and left, and what
/// became of the tenant's database.
fn deleted_answer(erased: erase::Erased, database: String) -> ExecResult {
    ExecResult {
        position: None,
        rows: vec![json!({
            "space": erased.space,
            "rowsDeleted": erased.total_deleted(),
            // What versions left behind here, reached with the rest
            // (`$orphans`, plan-versions.md §2.7).
            "orphans": erased.orphans,
            "database": database,
            "deleted": erased.deleted.iter().map(|(t, n)| json!({
                "table": t, "rows": n,
            })).collect::<Vec<_>>(),
            "retained": erased.retained,
            "logGroups": erased.disclosure.log_groups,
            "insideUndoHorizon": erased.disclosure.inside_undo_horizon,
            "sealedPayloads": erased.disclosure.sealed_payloads,
            "strandedMirrors": erased.disclosure.stranded_mirrors.iter()
                .map(|c| c.name.clone()).collect::<Vec<_>>(),
            // Reported, not silent. An owner ending a space is owed the
            // count of files that went with it — and a deployment with
            // no blob tier reports `0` for a stated reason rather than
            // omitting the key, so a reader never has to decide whether
            // absence meant "none" or "not looked at".
            "objectsDeleted": erased.objects_deleted,
            // D-S5: files in a bucket the tenant owns are not deleted.
            // Reported with the same count, store and digest the custody
            // entry holds, so the app can hand it to its own user.
            "objectsLeft": erased.objects_left.iter().map(|l| json!({
                "store": l.store,
                "count": l.count,
                "epochs": l.epochs,
                "digest": l.digest,
            })).collect::<Vec<_>>(),
        })],
        next_cursor: None,
    }
}

/// The import's name, which scopes `$importmap` and every batch
/// lease, so it is what makes a re-run a resume rather than a second
/// import. Required at the door; an empty string would still bind, so
/// it is checked here and refused as the bundle name is, because an
/// unnamed import cannot be resumed and the operator has to know
/// that before the first row lands rather than after the last.
fn import_name(bound: &BoundParams) -> Result<&str, ExecError> {
    let name = bound
        .0
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(import_refused(
            "unnamable_import: an import's name scopes its resume, so it must be a \
             plain name of at most 64 characters"
                .to_string(),
        ));
    }
    Ok(name)
}

/// `std.space.import`'s answer: what the import loaded, the pin it moved
/// and the backup record the bundle matched.
fn imported_answer(
    report: &ordo_exec::import::ImportReport,
    bundle: &str,
    pinned: Option<serde_json::Value>,
    came_from: serde_json::Value,
) -> ExecResult {
    ExecResult {
        position: None,
        rows: vec![json!({
            "space": report.space,
            "name": report.name,
            "bundle": bundle,
            "entities": report.entities.iter().map(|(n, c)| json!({
                "entity": n, "rows": c,
            })).collect::<Vec<_>>(),
            "rows": report.rows(),
            "groups": report.groups,
            "batchesWritten": report.batches_written,
            "batchesSkipped": report.batches_skipped,
            "objectsAttached": report.objects_attached,
            "objectsSkipped": report.objects_skipped,
            "peopleMapped": report.people_mapped,
            "profileRows": report.profile_rows,
            "pinned": pinned,
            "cameFrom": came_from,
        })],
        next_cursor: None,
    }
}

/// An import refused for something outside the request, the class first
/// in `text`.
fn import_refused(text: String) -> ExecError {
    ExecError::new(ErrorCode::ImportRefused, text)
}

/// A store's fault, told to the caller in fixed words that keep its class;
/// the driver's text goes to the server log only (security audit
/// 2026-11-05, L2).
fn store_fault(
    what: &str,
    class: ordo_fault::FaultClass,
    cause: &dyn std::fmt::Display,
) -> ExecError {
    eprintln!("exit ops: {what}: {cause}");
    ExecError::of_fault(
        class,
        ErrorCode::Internal,
        format!("{what} did not answer. Try again; the server log has the cause"),
    )
}

fn pin_moved(e: &ordo_exec::PoolError) -> bool {
    matches!(e, ordo_exec::PoolError::PinMoved { .. })
}

/// An import the space's move stopped.
struct Stopped<'a> {
    space: &'a str,
    /// The import's name, which a run again goes on under.
    name: &'a str,
    /// The version its rows were written as.
    version: &'a str,
    schema: &'a ordo_schema::Schema,
    pool: &'a Pool,
}

impl ExitOps {
    /// **Why an import stopped when its space moved, and how it goes on.**
    /// The rows it wrote stay, each batch whole. A bundle loads only on the
    /// version it was exported from, so the space goes back to that version
    /// and the same bundle under the same name ends there.
    async fn import_stopped(&self, s: Stopped<'_>) -> ExecError {
        match self.import_stopped_as(&s).await {
            Ok(why) => ExecError::new(ErrorCode::SpaceUnavailable, why),
            Err(e) => e,
        }
    }

    async fn import_stopped_as(&self, s: &Stopped<'_>) -> Result<String, ExecError> {
        let Stopped {
            space,
            name,
            version,
            schema,
            pool,
        } = *s;
        let at = |e: ordo_exec::PoolError| store_fault("the space's database", e.class(), &e);
        let written = ordo_exec::import::written(pool, &SpaceId(space.into()), name, schema)
            .await
            .map_err(|e| match e {
                ordo_exec::import::ImportError::Store(e) => at(e),
                e => import_refusal(e),
            })?;
        let held = ordo_exec::migrate::held_places(pool).await.map_err(at)?;
        let v = Versions::on(&self.pool);
        let pin = |e: registry::VersionRefusal| store_fault("the space's pin", e.class(), &e);
        let now = v.served_pin(space).await.map_err(pin)?.map(|(to, _)| to);
        let own = v
            .own_pin()
            .await
            .map_err(pin)?
            .is_some_and(|(own, _, _)| own == space);

        let from = now.as_deref().filter(|n| *n != version);
        let to = from.unwrap_or("<the version it moved to>");
        let back = match step_back(space, to, version, schema, &held, own) {
            Some(back) => back,
            None if own => format!("`ordo rollback --version {version}`"),
            None => format!("`ordo versions pin {space} {version}`"),
        };
        Ok(format!(
            "pin_moved: space `{space}` is moving from version `{version}`{}, so the import \
             `{name}` stopped. {} When the move has ended, the deployment owner moves the space \
             back: {back}. Then send the same bundle under the same name, and the import goes on \
             where it stopped",
            from.map(|n| format!(" to `{n}`")).unwrap_or_default(),
            match written {
                0 => "It wrote no row.".to_string(),
                n => format!("It wrote {n} row(s), which stay."),
            },
        ))
    }
}

/// The commands that bring `space` from `from` back to `to`, when its
/// amounts are at other places than `to` declares (`held`). `None` when no
/// amount has to be converted. `own` is the deployment's own space, which no
/// `--tenant` command moves.
fn step_back(
    space: &str,
    from: &str,
    to: &str,
    schema: &ordo_schema::Schema,
    held: &std::collections::BTreeMap<(String, String), u8>,
    own: bool,
) -> Option<String> {
    let places: Vec<String> = ordo_exec::migrate::places_moved(schema, held)
        .iter()
        .map(|m| format!("{}.{}=rescale", m.entity, m.column))
        .collect();
    if places.is_empty() {
        return None;
    }
    let step = format!(
        "ordo evolve --from {from} --to {to} --places {}",
        places.join(",")
    );
    Some(if own {
        format!("`{step} --run`")
    } else {
        format!("`{step}`, then `ordo evolve --tenant {space} --to {to}`")
    })
}

/// The name a bundle is answered under: its directory's own name, under
/// `ORDO_EXIT_BUNDLE_DIR/<space>/`. The whole path is the deployment
/// owner's, in the bundle's record (`std.deployment.backups`).
fn bundle_name(dir: &std::path::Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The bundle directory could not be made or read: the caller is not told
/// the server's paths.
fn bundle_dir_fault(path: &std::path::Path, e: std::io::Error) -> ExecError {
    eprintln!("exit ops: {}: {e}", path.display());
    ExecError::internal(
        "the bundle directory could not be prepared. The deployment owner checks the \
         server log, which names the path and the cause",
    )
}

/// The engine's refusals, given their wire names.
fn export_refusal(e: ExportError) -> ExecError {
    let message = e.to_string();
    match e {
        // The class `LoadRefusal::SchemaDrift` never had. Same fact, first
        // producer that meets a caller.
        ExportError::Drift { .. } => ExecError::new(ErrorCode::SchemaDrift, message),
        ExportError::PlacesMoved { .. } => ExecError::new(ErrorCode::SpaceUnavailable, message),
        // Custody could not open what the platform holds. The same fact
        // `sealed_open_failed` already names, reached from the other side.
        ExportError::SealedUnopened { .. } => ExecError::new(ErrorCode::SealedOpenFailed, message),
        // Custody's own words, and the disk's below, may name a server or a
        // path: they stay in the log.
        ExportError::KeyRelease(_) => {
            eprintln!("exit ops: {message}");
            ExecError::new(
                ErrorCode::SealedOpenFailed,
                "custody would not release a read lease for this space, so no sealed field can \
                 be opened. Try again; if it fails the same way, tell the deployment owner, \
                 whose log has the cause",
            )
        }
        ExportError::Store(e) => store_fault("the space's database", e.class(), &message),
        ExportError::Bundle(_) => {
            eprintln!("exit ops: {message}");
            ExecError::internal(
                "the export bundle could not be written. Try again; if it fails the same way, \
                 tell the deployment owner, whose log has the cause",
            )
        }
        _ => ExecError::internal(message),
    }
}

/// Every import refusal onto the wire, with its class kept as the first word
/// of the message.
///
/// **One code for fourteen classes**, argued at [`ErrorCode::ImportRefused`]:
/// the taxonomy is `ordo_exec::import`'s to extend, `plan-import.md` §7's
/// deferred work extends it, and a wire class per refusal would make each
/// increment an amendment to an inventory two tests enforce. The `Display`
/// impl already leads with the class, so the mapping here is a status
/// decision and nothing else.
///
/// **Two are deliberately other codes**, and both are cases where a class
/// already names the same fact from another direction:
///
/// - a ciphertext bundle is `sealed_unsupported`, which is what the door
///   says about every other sealed value it cannot open;
/// - a bundle the destination's own blob door refused keeps **the door's**
///   class, exactly as `row_refused` keeps the write protocol's, because the
///   operator's next act is decided by the door's answer and not by the fact
///   that an import was what asked.
fn import_refusal(e: ordo_exec::import::ImportError) -> ExecError {
    use ordo_exec::import::ImportError as E;
    let message = e.to_string();
    match e {
        E::SealedCiphertext => ExecError::new(ErrorCode::SealedUnsupported, message),
        // The door already answered in the vocabulary an operator acts on.
        // `blob_refused: <class>: …` would bury it one level down.
        E::BlobRefused { .. } => ExecError::new(ErrorCode::AccessGuard, message),
        // Neither is the caller's to repair, and an operator has to be able
        // to tell a database or a store fault from a bundle defect.
        E::Store(e) => store_fault("the space's database", e.class(), &message),
        E::Bundle(_) => ExecError::internal(message),
        E::FormatUnknown { .. }
        | E::BundleIncomplete { .. }
        | E::ArtifactMismatch { .. }
        | E::FieldMismatch { .. }
        | E::SpaceNotEmpty { .. }
        | E::CyclicEntities { .. }
        | E::TreeCycle { .. }
        | E::UnresolvedRef { .. }
        | E::RowRefused { .. }
        | E::Unencodable { .. }
        | E::BlobDoorMissing { .. }
        | E::BlobUnplaced { .. }
        | E::BlobTierUnsupported { .. }
        // The people map's three, and they are `import_refused` for the
        // same reason as the rest: each names something outside the request
        // that an operator repairs before retrying the identical call. Adding
        // a member to the destination, correcting the map, or choosing a new
        // import name are all acts on the deployment rather than edits to a
        // parameter.
        | E::PeopleUnknown { .. }
        | E::PeopleAmbiguous { .. }
        | E::PeopleChanged { .. }
        // A profile that cannot be restored faithfully: an op the program no
        // longer has, a member the map cannot place, or a destination that
        // already has a profile. Each is repaired outside the request.
        | E::ProfileRefused { .. }
        // Access rows are restored as the space's owner: the owner runs it.
        | E::NotOwner { .. } => ExecError::new(ErrorCode::ImportRefused, message),
        _ => ExecError::internal(message),
    }
}

fn erase_refusal(e: EraseRefusal) -> ExecError {
    let message = e.to_string();
    match e {
        EraseRefusal::NotConfirmed { .. } => ExecError::new(ErrorCode::NotConfirmed, message),
        // `invalid_param`, not a new class, and not `not_found`. The
        // request named a space this route does not serve, which is a
        // property of the request, and that is the same argument the blob
        // door makes for refusing a tier by name. Not `not_found`,
        // because a system space is not hidden: every tenant reads it, so
        // pretending it does not exist would be a lie the caller can
        // already disprove.
        EraseRefusal::SystemSpace { .. } => ExecError::new(ErrorCode::InvalidParam, message),
        EraseRefusal::ConsumerPinned { .. } => ExecError::new(ErrorCode::SpacePinned, message),
        // Custody refused, so nothing was deleted. 500 with its own name
        // for `sealed_open_failed`'s reason: the caller can do nothing
        // about it, and an operator must be able to tell a custody fault
        // from an unknown panic.
        EraseRefusal::Custody(_) => ExecError::new(ErrorCode::SealedOpenFailed, message),
        // Told as every write is: one to send again says so.
        EraseRefusal::Store(e) => ordo_exec::pool_refusal(&e),
        _ => ExecError::internal(message),
    }
}

/// `std.space.export`, `std.space.import` and `std.space.delete`.
pub fn specs() -> Vec<OpSpec> {
    vec![
        // ── the exit ops (`definition-language.md` §8) ──
        //
        // `Write` rather than `Read` for the export, and the choice is not
        // cosmetic: `OpKind` fixes the HTTP verb, and an export produces a
        // durable artifact on the deployment's disk and a disclosure record in
        // the owner's security stream. A `GET` that does both would be a `GET`
        // with side effects, which every cache and every prefetcher in the
        // world is entitled to repeat.
        OpSpec {
            name: EXPORT.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![ParamSpec {
                // A **bool**, not a `mode: text` with two legal spellings,
                // and the difference is which layer refuses a typo. Text
                // would put an enum check inside the handler — and an
                // executor may not say `invalid_param`, which is the
                // door's word, so a typo would have reached the caller as
                // `internal`. A bool has no invalid value: `bind_params`
                // type-checks it at the door, in the door's own
                // vocabulary, before the op is reached.
                //
                // Absent (or false) is *opened*, which is `migration.md`
                // §6's disclosure and what an owner leaving the platform
                // wants. The one thing this must never do is fall back to
                // total disclosure on a value it did not understand.
                name: "ciphertext".to_string(),
                ty: ParamTy::Bool,
                required: false,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("version"),
                FieldSpec::new("sealed"),
                FieldSpec::new("bundle"),
                FieldSpec::new("members"),
                FieldSpec::new("entities"),
                FieldSpec::new("rows"),
                FieldSpec::new("logGroups"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        // `std.space.import` (11-10a), and it is a `Write` for a stronger
        // reason than the export's: it writes every row in the bundle
        // through the write protocol. The verb is the honest one.
        OpSpec {
            name: IMPORT.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Write,
            params: vec![
                ParamSpec {
                    // A **staged bundle's name**, never a path. The door
                    // type-checks that it is text and the handler refuses
                    // anything that is not a plain name, so `..` never
                    // reaches the filesystem: see `ExitOps::staged` for why
                    // an illegal name and an absent bundle are one refusal.
                    name: "bundle".to_string(),
                    ty: ParamTy::Text { max_len: Some(128) },
                    required: true,
                    bounds: None,
                },
                ParamSpec {
                    // The import's name, and it is **required** because it
                    // is the resume key. Two runs under one name resume
                    // each other and two names are two imports, so a
                    // default would silently decide which of those an
                    // operator meant on the one call where it matters: the
                    // retry after a crash.
                    name: "name".to_string(),
                    ty: ParamTy::Text { max_len: Some(64) },
                    required: true,
                    bounds: None,
                },
            ],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("name"),
                FieldSpec::new("bundle"),
                FieldSpec::new("entities"),
                FieldSpec::new("rows"),
                FieldSpec::new("groups"),
                FieldSpec::new("batchesWritten"),
                FieldSpec::new("batchesSkipped"),
                FieldSpec::new("objectsAttached"),
                FieldSpec::new("objectsSkipped"),
                FieldSpec::new("peopleMapped"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            // **Not required, and the import's own name is why.** Item 44
            // put an `Idempotency-Key` on `std.space.create` because a
            // retried create with no key mints a second tenant. A retried
            // import under the same name resumes the first one: the batch
            // leases in `$replay` are keyed by the import name and
            // fingerprinted by their source ids. The parameter is the
            // idempotency key.
            //
            // **It is weaker than this comment used to claim.** It said a
            // changed bundle under a used name "refuses rather than
            // skipping". The fingerprint covers ids and not values, so a
            // bundle with the same ids and different values resumes and
            // reports success over a mixture of old and new rows
            // (`security-review-6.md` S6-006). Whether a header would have
            // been stronger is therefore open again, and is not decided
            // here.
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
        OpSpec {
            name: DELETE.to_string(),
            version_hash: PLATFORM_VERSION.to_string(),
            kind: OpKind::Delete,
            params: vec![ParamSpec {
                // The confirmation is the space's own id typed back. A
                // `required` boolean would be supplied for free by any retry,
                // and a token the platform issued would make the platform the
                // party that decided.
                name: "confirm".to_string(),
                ty: ParamTy::Text { max_len: Some(128) },
                required: true,
                bounds: None,
            }],
            output_fields: vec![
                FieldSpec::new("space"),
                FieldSpec::new("rowsDeleted"),
                FieldSpec::new("deleted"),
                FieldSpec::new("retained"),
                FieldSpec::new("logGroups"),
                FieldSpec::new("insideUndoHorizon"),
                FieldSpec::new("sealedPayloads"),
                FieldSpec::new("strandedMirrors"),
                FieldSpec::new("objectsDeleted"),
                FieldSpec::new("objectsLeft"),
                // E7: what deleting the tenant did to the identities it made.
                FieldSpec::new("identities"),
                // What versions left behind that the erasure reached
                // (`$orphans`, plan-versions.md §2.7).
                FieldSpec::new("orphans"),
            ],
            live_capable: false,
            reads_external: false,
            sync: Syncability::NotSyncable(NotSyncable::NotARead),
            requires_idempotency_key: false,
            public: Default::default(),
            refinable: RefineTier::None,
            aggregate_only: false,
            mode_label: None,
            cost: OpCost::default(),
        },
    ]
}
