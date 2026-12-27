//! The database pools the `--direct` commands open.

use super::flags::Flags;
use super::outcome::Outcome;
use ordo_commandlog::SpaceId;
use ordo_exec::witness::Witness;
use ordo_exec::{Pool, PoolConfig};

/// The pool these commands run against: `PoolConfig::from_env`, with
/// `--db` overriding the database name so one deployment's owner can
/// point at one space's database without exporting a variable.
pub(super) fn pool_config(f: &Flags) -> PoolConfig {
    let mut cfg = PoolConfig::from_env();
    // Two connections: these commands are sequential, and a deployment owner tool
    // must not take a share of a live deployment's connection budget it
    // does not need.
    cfg.size = 2;
    if let Some(db) = f.named.get("--db") {
        cfg.db = db.clone();
    }
    cfg
}

pub(crate) async fn connect(flags: &Flags) -> Result<Pool, Outcome> {
    Pool::connect(pool_config(flags))
        .await
        .map_err(|e| Outcome::failed(format!("database: {e}")))
}

/// The witness handle over the **control** database (`--control-db`,
/// defaulting to `--db`).
///
/// Defaulting to `--db` is the single-database deployment, which is the
/// common one and the one whose limit the howto states: one database means
/// the witness is restored with the chain by a whole-database PITR, and the
/// receivers' attestations are what catch that case. A routed deployment
/// passes `--control-db` and gets a record a space restore cannot touch.
///
/// A second pool rather than a clone when the names differ, because they
/// are two databases.
pub(crate) async fn witness_for(flags: &Flags, space_pool: &Pool) -> Result<Witness, Outcome> {
    control_pool(flags, space_pool).await.map(Witness::new)
}

/// The control database: `--control-db` when it names another one than
/// `--db`, else the space's own pool.
pub(crate) async fn control_pool(flags: &Flags, space_pool: &Pool) -> Result<Pool, Outcome> {
    match flags.named.get("--control-db") {
        Some(db) if Some(db) != flags.named.get("--db") => {
            let mut cfg = pool_config(flags);
            cfg.db = db.clone();
            Pool::connect(cfg)
                .await
                .map_err(|e| Outcome::failed(format!("control database: {e}")))
        }
        _ => Ok(space_pool.clone()),
    }
}

/// The database that says where each tenant's rows are: `--control-db`, or
/// the default one.
pub(crate) async fn directory_pool(flags: &Flags) -> Result<Pool, Outcome> {
    let mut cfg = pool_config(flags);
    if let Some(db) = flags.named.get("--control-db") {
        cfg.db = db.clone();
    }
    Pool::connect(cfg)
        .await
        .map_err(|e| Outcome::failed(format!("database: {e}")))
}

/// Where `control` says `space`'s rows are, or `None` for a space on
/// `control` itself.
pub(crate) async fn attachment(
    control: &Pool,
    space: &SpaceId,
) -> Result<Option<ordo_exec::spacedb::DbAttachment>, Outcome> {
    // `$spacedb` is not part of `ensure_platform_tables` (it is written by
    // exactly one production caller, `prepare_target`, and read by the
    // resolver and by this command) — a deployment owner dialling a control
    // database from before 18d shipped anywhere near it must still get a
    // clean "unattached" rather than a table-does-not-exist refusal.
    ordo_exec::spacedb::ensure_table(control)
        .await
        .map_err(|e| Outcome::failed(format!("database: {e}")))?;
    // `spacedb` keys on `ordo_crypto::SpaceId`; this module's `SpaceId` is
    // `ordo_commandlog`'s, the chain's own type. Both are a bare string
    // newtype over the identical id, so this is a rewrap, not a lookup.
    let lookup_key = ordo_crypto::custody::SpaceId(space.0.clone());
    ordo_exec::spacedb::lookup(control, &lookup_key)
        .await
        .map_err(|e| Outcome::failed(format!("database: {e}")))
}

/// `space`'s own database and its label, found through `control`, or `None`
/// for a space on `control` itself.
pub(crate) async fn tenant_pool(
    flags: &Flags,
    control: &Pool,
    space: &SpaceId,
) -> Result<Option<(Pool, String)>, Outcome> {
    let Some(a) = attachment(control, space).await? else {
        return Ok(None);
    };
    let label = ordo_exec::route::target_label(&a.host, a.port, &a.db);
    let template = pool_config(flags);
    // `$deployment` is the password this command already holds for
    // the control database, so a tenant on the deployment's own
    // cluster needs no second copy in the directory: the door dials
    // it the same way (`runtime::tenant_credentials`). Any other
    // label is refused naming ORDO_TENANT_CREDENTIALS.
    let credentials = ordo_host::runtime::tenant_credentials(
        ordo_host::runtime::credentials_from_env().map_err(|e| Outcome::failed(format!("{e}")))?,
        template.password.clone(),
    );
    let cfg = ordo_exec::route::target_config(&a, credentials.as_ref(), &template)
        .map_err(|e| Outcome::failed(format!("database ({label}): {e}")))?;
    let pool = Pool::connect(cfg)
        .await
        .map_err(|e| Outcome::failed(format!("database ({label}): {e}")))?;
    Ok(Some((pool, label)))
}
