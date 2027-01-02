//! `ordo restore`.

use super::checkpoint_keys::now;
use super::connect::{connect, directory_pool, pool_config, tenant_pool, witness_for};
use super::flags::Flags;
use super::outcome::Outcome;
use ordo_commandlog::{RestoreSource, SpaceId, Timestamp};
use ordo_exec::undo::Db;
use ordo_exec::witness::Witness;
use ordo_exec::{undo, Pool};

// ── restore ──────────────────────────────────────────────────────────────

/// `ordo restore --record` — write the restore marker for a restore that
/// has already happened.
///
/// # This tool attributes, it does not authenticate
///
/// There is no step-up on this command and there cannot be one. A step-up
/// is a door ceremony, and the boot assertion refuses to serve the space
/// until the marker exists, so the door is closed at exactly the moment the
/// marker is needed. The deployment owner is named by `--as` and the name is
/// asserted, the same posture `ordo keys init --as` takes and states. What
/// joins the marker to an authenticated record is the correlation it shares
/// with the `custody-action` in the security-event stream.
///
/// # The source is never unknown
///
/// A restore from an unidentifiable source is refused (exit 2). `--at` for
/// a point-in-time restore, in **seconds**, the unit the chain uses
/// everywhere; `--digest` for a bundle, which is the manifest's own SHA-256
/// that `std.space.export` reports.
///
/// # `--tenant`: named by id, resolved through `$spacedb` (18d R-O1)
///
/// Without it, this command dials the space's database from `--db` and the
/// witness from `--control-db`, trusting the deployment owner to point each at the
/// right place — fine for one database, and with N targets it is two
/// independent chances to name the wrong host, with the failure being a
/// chain compared against the wrong witness. `--tenant` takes the control
/// connection instead (`--control-db`, or `--db`'s own default) and a
/// tenant id (`--space`, which is what the id already is: see
/// `ordo_host::tenants`), resolves the tenant's database through
/// `$spacedb`, and prints which database it resolved. `--db` is refused
/// alongside it: two ways to name where the rows are is the exact hazard
/// this flag exists to remove, and guessing which one the deployment owner meant
/// is worse than refusing. The manual form (no `--tenant`) is unchanged and
/// stays as break-glass, for a host `$spacedb` cannot resolve or an
/// deployment owner who does not trust what is stored.
///
/// # `--tenant`: the pin follows the restored data (§2.9, increment 17)
///
/// A tenant's own database restored from a snapshot taken on another
/// version records that version in its `$migrations`. Before the marker,
/// the version is checked against what this deployment stores: one it does
/// not store is refused, naming it, and nothing is recorded. After the
/// marker, `Versions::restore_pin` moves the tenant's pin to it, cause
/// `restore`, or leaves the pin ahead and the tenant closed when that
/// version is revoked or below `versions.minimum` (Q13). The manual form
/// does the same when `--control-db` names a database other than `--db`.
pub(super) async fn restore(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--record",
        "--space",
        "--db",
        "--control-db",
        "--tenant",
        "--as",
        "--source",
        "--at",
        "--digest",
        "--pre-restore-head",
        "--restored-from",
        "--unattested",
        "--again",
    ]) {
        return Outcome::usage(e);
    }
    if !flags.has("--record") {
        return Outcome::usage(
            "ordo restore --record --space <spc> --as <who> \
             (--source pitr --at <secs> | --source bundle --digest <hex>) \
             [--tenant]\n"
                .into(),
        );
    }
    if flags.has("--tenant") && flags.named.contains_key("--db") {
        return Outcome::usage(
            "`--tenant` resolves the database through `$spacedb`; `--db` names it \
             directly. Both together are two chances to name the wrong one — drop \
             one.\n"
                .into(),
        );
    }
    let space = match flags.require("--space") {
        Ok(s) => SpaceId(s.to_string()),
        Err(e) => return Outcome::usage(e),
    };
    let deployment_owner = match flags.require("--as") {
        Ok(s) => s.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let source = match restore_source(&flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    let pre_restore_head = match pre_restore_head(&flags) {
        Ok(h) => h,
        Err(e) => return Outcome::usage(e),
    };
    let source_digest = match &source {
        RestoreSource::Bundle { manifest_sha256 } => Some(
            manifest_sha256
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        ),
        _ => None,
    };

    let (pool, witness, resolved, control) = match restore_target(&flags, &space).await {
        Ok(t) => t,
        Err(o) => return o,
    };
    // **The version the restored data is at** (§2.9, increment 17), read
    // before the marker: a version this deployment does not store is
    // refused here, and the tenant stays closed until it is stored and this
    // runs again.
    let data_version = match &control {
        None => None,
        Some(control) => match restored_version(control, &pool, &space).await {
            Ok(v) => v,
            Err(o) => return o,
        },
    };
    let db = Db::Pool(&pool);
    let before = undo::continuity(db, &witness, &space)
        .await
        .map(|c| c.to_string())
        .unwrap_or_else(|e| format!("unreadable ({e})"));

    let restored_from = match flags.named_value("--restored-from") {
        None => None,
        Some(v) => match v.parse::<u64>() {
            Ok(i) => Some(i),
            Err(_) => return Outcome::usage(format!("`--restored-from` is an index, not `{v}`")),
        },
    };
    let actor = deployment_owner.clone();
    let at = match now() {
        Ok(at) => at,
        Err(e) => return Outcome::failed(e),
    };
    let rec = undo::RestoreRecord {
        operator: deployment_owner,
        source,
        pre_restore_head,
        again: flags.has("--again"),
        restored_from,
    };
    match undo::record_restore(&pool, &witness, &space, rec).await {
        Ok(r) => {
            let after = undo::continuity(db, &witness, &space)
                .await
                .map(|c| c.to_string())
                .unwrap_or_else(|e| format!("unreadable ({e})"));
            let mut out = String::new();
            if let Some(label) = &resolved {
                out.push_str(&format!("database {label}\n"));
            }
            out.push_str(&format!(
                "space   {space}\ncontinuity before  {before}\n\
                 RECORDED marker at index {} · restored from ({}, {}) · hash {}\n",
                r.idx, r.restored_from.0, r.restored_from.1, r.hash
            ));
            if let Some(from) = r.defaulted {
                out.push_str(&format!("pre-restore head defaulted from {from}\n"));
            }
            if r.gap > 0 {
                out.push_str(&format!(
                    "gap     {} write{} landed between the restore and this record; \
                     `restored from` is where history broke and the marker's `prev` is \
                     where it was written\n",
                    r.gap,
                    if r.gap == 1 { "" } else { "s" }
                ));
            }
            out.push_str(&format!("audit   {}\n", r.audit));
            out.push_str(&format!(
                "witness {}\n",
                if r.witnessed {
                    "recorded in the control database"
                } else {
                    "NOT WITNESSED — run this again to complete the record"
                }
            ));
            out.push_str(&format!(
                "attest  {}\n",
                if r.cursor_reset {
                    "the sink's cursor now reads the position history resumed at; every head \
                     the chain still agrees with is delivered by (position, head), so a reused \
                     position is sent again"
                } else {
                    "no attestation sink for this space, so nothing to re-point"
                }
            ));
            out.push_str(match r.looked_again {
                Some(true) => {
                    "keys    marked: the server looks at this database again for an earlier \
                     signing key, while one is listed\n"
                }
                Some(false) => {
                    "keys    nothing to mark: the server kept no look at this database for an \
                     earlier signing key\n"
                }
                None => {
                    "keys    not marked: the control database did not answer. While an earlier \
                     signing key is listed the server looks at this database again within \
                     ORDO_CHECKPOINT_KEY_CHANGE_AGAIN_SECS; `ordo checkpoint --keys --space <id> \
                     --fresh` looks now\n"
                }
            });
            out.push_str(&format!("continuity after   {after}\n"));
            // **What the restore came from** (§2.9): the record Ordo made
            // when it took the bundle, by digest.
            out.push_str(&backup_line(control.as_ref(), &source_digest).await);
            if let (Some(control), Some(data)) = (&control, &data_version) {
                match ordo_host::versions::Versions::on(control)
                    .restore_pin(&space.0, data, &actor, at.0)
                    .await
                {
                    Ok(pin) => out.push_str(&restore_pin_line(&space.0, &pin)),
                    Err(e) => {
                        out.push_str(&format!("version REFUSED {e}\n"));
                        return Outcome::failed(out);
                    }
                }
            }
            if r.witnessed {
                Outcome::ok(out)
            } else {
                Outcome::failed(out)
            }
        }
        Err(e) => {
            let prefix = resolved
                .as_deref()
                .map(|label| format!("database {label}\n"))
                .unwrap_or_default();
            Outcome::failed(format!("{prefix}space   {space}\nREFUSED {e}\n"))
        }
    }
}

/// The space's own pool and the control witness, resolved one of two ways
/// (18d R-O1's own doc, above `restore`, argues the choice).
///
/// Returns the database this call actually used, for the report — `None`
/// in the manual form, which already knows what it typed and gains
/// nothing from being told back.
/// The version a restored tenant database records, checked against what
/// this deployment stores (`Versions::restore_check`). `None` for a
/// database that records none (provisioned before versions were recorded).
async fn restored_version(
    control: &Pool,
    pool: &Pool,
    space: &SpaceId,
) -> Result<Option<String>, Outcome> {
    let data = match ordo_exec::spacedb::recorded_version(pool).await {
        Ok(ordo_exec::spacedb::TargetVersion::At(v)) => v,
        Ok(ordo_exec::spacedb::TargetVersion::Unknown) => return Ok(None),
        Err(e) => return Err(Outcome::failed(format!("database: {e}\n"))),
    };
    match ordo_host::versions::Versions::on(control)
        .restore_check(&space.0, &data)
        .await
    {
        Ok(_) => Ok(Some(data)),
        Err(e) => Err(Outcome::failed(format!(
            "space   {space}\nREFUSED {e}\nNothing was recorded, and the tenant stays closed\n"
        ))),
    }
}

/// The line a restore prints for the record of the bundle it came from, or
/// that there is none. A point-in-time restore has no bundle. Without the
/// control database (`--db` alone) there is nowhere to look, and it says so.
async fn backup_line(control: Option<&Pool>, digest: &Option<String>) -> String {
    let Some(digest) = digest else {
        return "backup  none: a point-in-time restore comes from the deployment's own backup, \
                which Ordo does not record\n"
            .into();
    };
    let Some(control) = control else {
        return format!(
            "backup  not looked up: no control database named (`--tenant`, or `--control-db`); \
             digest {digest}\n"
        );
    };
    match ordo_host::backups::find(control, digest).await {
        Ok(Some(b)) => format!("backup  {}\n", b.line()),
        Ok(None) => format!("backup  {}\n", ordo_host::backups::none_line(digest)),
        Err(e) => format!("backup  not read: {e}\n"),
    }
}

/// One line for where a restore left the tenant's pin.
fn restore_pin_line(space: &str, pin: &ordo_host::versions::RestorePin) -> String {
    use ordo_host::versions::RestorePin;
    match pin {
        RestorePin::Unchanged { version } => {
            format!("version {version}, the tenant's pin already\n")
        }
        RestorePin::Pinned { change } => format!(
            "version PINNED {} -> {} · cause restore · epoch {}. The tenant serves {}; it \
             moves on with a rollout or `ordo versions pin {space} <version>`\n",
            change.from.as_deref().unwrap_or("(none)"),
            change.to,
            change.epoch,
            change.to,
        ),
        RestorePin::Held { data, pin, why } => {
            let pin = pin.as_deref().unwrap_or("(none)");
            format!(
                "version HELD the data is at {data} and the pin stays at {pin}: {why}. The \
                 tenant is closed until its database is brought to {pin} (the catch-up does \
                 it for the active version, or `ordo versions pin {space} <version>`)\n"
            )
        }
    }
}

/// The fourth part is the control database when the tenant sits on a
/// database of its own (`--tenant` form only): where its pin is, which a
/// restore of that database moves to the data's version (§2.9).
async fn restore_target(
    flags: &Flags,
    space: &SpaceId,
) -> Result<(Pool, Witness, Option<String>, Option<Pool>), Outcome> {
    if !flags.has("--tenant") {
        let pool = connect(flags).await?;
        let witness = witness_for(flags, &pool).await?;
        // A control database apart from the tenant's (`--control-db` other
        // than `--db`) holds the pin, which follows the restored data as it
        // does with `--tenant`. One database for both was restored whole,
        // pins and all, so nothing moves.
        let control = match flags.named.get("--control-db") {
            Some(db) if Some(db) != flags.named.get("--db") => {
                let mut cfg = pool_config(flags);
                cfg.db = db.clone();
                Some(
                    Pool::connect(cfg)
                        .await
                        .map_err(|e| Outcome::failed(format!("control database: {e}\n")))?,
                )
            }
            _ => None,
        };
        return Ok((pool, witness, None, control));
    }
    // The control connection: `--control-db`, or `--db`'s own default —
    // the same fallback `witness_for` already uses for the single-database
    // case, and correct here for the identical reason. `--db` itself is
    // refused alongside `--tenant` above, so this can only read the
    // default or an explicit `--control-db`.
    let control = directory_pool(flags).await?;
    // The witness is always the control database (R-O2: the witness is
    // never restored, and it is what makes a restore checkable), never the
    // resolved target — a tenant on its own perimeter has no witness of its
    // own to be.
    let witness = Witness::new(control.clone());
    Ok(match tenant_pool(flags, &control, space).await? {
        // Unattached: this tenant's rows are on the database this call is
        // already holding open, exactly as every space with no `$spacedb`
        // row is served from the deployment's default.
        None => (
            control,
            witness,
            Some("default (unattached)".to_string()),
            None,
        ),
        Some((pool, label)) => (pool, witness, Some(label), Some(control)),
    })
}

/// `--source pitr --at <secs>` or `--source bundle --digest <hex>`.
fn restore_source(f: &Flags) -> Result<RestoreSource, String> {
    match f.named_value("--source") {
        Some("pitr") => {
            let at = f
                .named_value("--at")
                .ok_or("`--source pitr` needs `--at <seconds>`")?;
            at.parse()
                .map(|s| RestoreSource::Pitr { at: Timestamp(s) })
                .map_err(|_| format!("`--at` is seconds since the epoch, not `{at}`"))
        }
        Some("bundle") => {
            let hex = f
                .named_value("--digest")
                .ok_or("`--source bundle` needs `--digest <hex>`")?;
            hex32(hex)
                .map(|manifest_sha256| RestoreSource::Bundle { manifest_sha256 })
                .map_err(|e| format!("`--digest`: {e}"))
        }
        Some(other) => Err(format!("`--source` is `pitr` or `bundle`, not `{other}`")),
        None => {
            Err("`--source` is required: a restore from an unidentifiable source is refused".into())
        }
    }
}

/// `--pre-restore-head <idx>:<hex>`, or `--unattested`, or nothing, which
/// lets `record_restore` take its default.
fn pre_restore_head(f: &Flags) -> Result<Option<(u64, ordo_commandlog::ChainHash)>, String> {
    if f.has("--unattested") {
        if f.named_value("--pre-restore-head").is_some() {
            return Err("`--unattested` and `--pre-restore-head` say different things".into());
        }
        return Ok(None);
    }
    let Some(v) = f.named_value("--pre-restore-head") else {
        return Ok(None);
    };
    let (idx, hex) = v
        .split_once(':')
        .ok_or("`--pre-restore-head` is `<idx>:<hex>`")?;
    let idx: u64 = idx
        .parse()
        .map_err(|_| format!("`--pre-restore-head`: `{idx}` is not an index"))?;
    Ok(Some((
        idx,
        ordo_commandlog::ChainHash(hex32(hex).map_err(|e| format!("`--pre-restore-head`: {e}"))?),
    )))
}

pub(super) fn hex32(s: &str) -> Result<[u8; 32], String> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("expected 64 lowercase hex characters, got `{s}`"));
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
            .map_err(|_| "not hexadecimal".to_string())?;
    }
    Ok(out)
}
