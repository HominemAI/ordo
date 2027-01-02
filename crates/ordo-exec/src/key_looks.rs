//! What a restore tells the looks for an earlier signing key
//! (`ordo_secstream::key_needs`, whose `$keylooks` this writes to). A leaf, so
//! that `undo` can name it.

use ordo_crypto::custody::SpaceId;

use crate::{sql_lit, Pool, PoolError};

/// A database as `$keylooks` names it (`ordo_secstream::key_needs`), from a
/// row of `$spacedb`.
pub const PLACE: &str = "\"host\" || ':' || \"port\" || '/' || \"db\"";

/// The data of `space` was put back from a backup, so what was found when its
/// database was last looked at for an earlier signing key is no longer known.
/// The next pass looks at it first, and until then no report calls it clean.
/// Nothing where no such pass was ever made.
pub async fn look_again(control: &Pool, space: &SpaceId) -> Result<(), PoolError> {
    let made = control
        .rows(&format!(
            "SELECT to_regclass('\"$keylooks\"') IS NOT NULL \
                AND to_regclass('\"$spacedb\"') IS NOT NULL"
        ))
        .await?;
    if made.first().and_then(|row| row.first()?.as_deref()) != Some("t") {
        return Ok(());
    }
    let own = format!(
        "SELECT {PLACE} FROM \"$spacedb\" WHERE \"$space\" = {}",
        sql_lit(&space.0)
    );
    control
        .rows(&format!(
            "UPDATE \"$keylooks\" SET \"next\" = 0, \"looked\" = NULL \
             WHERE \"place\" IN ({own}) \
                OR (NOT EXISTS ({own}) AND \"place\" IN ('control', 'default'))"
        ))
        .await
        .map(|_| ())
}
