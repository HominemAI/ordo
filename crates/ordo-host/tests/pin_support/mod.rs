//! A pin another node moved, for the tests of an act this node makes while
//! it still holds the pin before.

use ordo_host::spaces::Spaces;

/// The own space's pin is at `epoch` in the control database, and another
/// node wrote under it. `spaces`' node still holds the epoch before.
pub async fn moved_by_another_node(
    pool: &ordo_exec::Pool,
    spaces: &Spaces,
    space: &str,
    epoch: i64,
) {
    let version = spaces.deployment().current().version.clone();
    for sql in [
        "CREATE TABLE IF NOT EXISTS \"$own_pin\" (\"space\" text PRIMARY KEY, \
         \"version\" text NOT NULL, \"epoch\" bigint NOT NULL)"
            .to_string(),
        "DELETE FROM \"$own_pin\"".to_string(),
        format!("INSERT INTO \"$own_pin\" VALUES ('{space}', '{version}', {epoch})"),
        ordo_exec::PIN_FENCE_DDL.to_string(),
        format!(
            "INSERT INTO \"$pin_fence\" (\"space\", \"epoch\") VALUES ('{space}', {epoch}) \
             ON CONFLICT (\"space\") DO UPDATE SET \"epoch\" = EXCLUDED.\"epoch\""
        ),
    ] {
        pool.rows(&sql).await.expect("another node's pin");
    }
    spaces.deployment().note_pin(space, &version, epoch - 1, 0);
    assert_eq!(
        spaces.deployment().pin_of(space),
        Some((version, epoch - 1)),
        "this node is a pin behind"
    );
}
