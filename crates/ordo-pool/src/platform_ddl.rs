//! The text of Ordo's own tables that live with the executor's modules,
//! here because [`crate::Pool::ensure_platform_tables`] creates them.
//!
//! Each module that reads and writes one of these tables in `ordo-exec`
//! re-exports its statement at the old path (`ordo_exec::commandlog::
//! COMMANDLOG_DDL` and the rest). Only the text moved; the code over the
//! tables stayed with its module. The sign-in directory's tables are here
//! too, for the shape gate's shadow; `ordo_signin::principal_directory`
//! re-exports them.

// From `ordo_exec::commandlog`.
/// The durable chain and its signed checkpoints.
///
/// Created once at startup by [`crate::Pool::ensure_platform_tables`] for
/// the same reason the other platform tables are: `CREATE TABLE IF NOT
/// EXISTS` takes a lock even as a no-op, and running it inside an open
/// transaction blocks every other transaction that runs the same guard.
///
/// `body` is the **canonical encoding** — the exact bytes the chain hashed,
/// not a re-serialization of them. Storing anything else would mean the
/// thing verified and the thing stored were two different artifacts, and
/// the difference would be invisible until it mattered.
///
/// # `$checkpoints` is keyed by position **and head**
///
/// Ruled 2026-09-20 (`checkpoint-key`). A restore rewinds the chain and it
/// grows again through positions an earlier checkpoint already holds, so one
/// position can carry both an orphaned checkpoint, signed over history the
/// restore discarded, and a current one signed over the history the chain
/// holds now. Under `PRIMARY KEY ("space", "upto")` the second of those is
/// dropped by the insert's `ON CONFLICT`, and the space has no current
/// anchor until it writes past the orphan.
///
/// The change is **additive and idempotent**: the primary key is dropped if
/// it is there and a unique index over the three columns is created if it is
/// not, so a database created before the rule and one created after it end
/// in the same shape and neither loses a row. Deleting the orphan instead is
/// what a dishonest operator would do, and `plan-production-ops.md` rules it
/// out by name.
pub const COMMANDLOG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$commandlog\" ( \
  \"space\" text NOT NULL, \
  \"idx\" bigint NOT NULL, \
  \"correlation\" text NOT NULL, \
  \"actor\" text NOT NULL, \
  \"prev\" bytea NOT NULL, \
  \"hash\" bytea NOT NULL, \
  \"body\" bytea NOT NULL, \
  PRIMARY KEY (\"space\", \"idx\") \
); \
CREATE UNIQUE INDEX IF NOT EXISTS \"$commandlog_correlation\" \
  ON \"$commandlog\" (\"space\", \"correlation\"); \
CREATE INDEX IF NOT EXISTS \"$commandlog_elsewhere\" \
  ON \"$commandlog\" (\"correlation\"); \
CREATE TABLE IF NOT EXISTS \"$checkpoints\" ( \
  \"space\" text NOT NULL, \
  \"upto\" bigint NOT NULL, \
  \"head\" bytea NOT NULL, \
  \"at\" bigint NOT NULL, \
  \"key_id\" text NOT NULL, \
  \"signature\" bytea NOT NULL \
); \
ALTER TABLE \"$checkpoints\" DROP CONSTRAINT IF EXISTS \"$checkpoints_pkey\"; \
CREATE UNIQUE INDEX IF NOT EXISTS \"$checkpoints_position_head\" \
  ON \"$checkpoints\" (\"space\", \"upto\", \"head\")";

// From `ordo_exec::secevent`.
/// The stream's tables. Created at startup by
/// [`crate::Pool::ensure_platform_tables`], for the reason every other
/// platform table is: `CREATE TABLE IF NOT EXISTS` takes a lock even as a
/// no-op.
///
/// `scope` is the storage key — a space id, or the reserved
/// `ordo_secevent::DEPLOYMENT_KEY`, which is not a valid space id and so
/// cannot collide with one.
///
/// `subject`, `op`, `kind` and `about` are denormalized out of the body so
/// an operator can filter without decoding every row. They are a **copy**,
/// not the record: verification reads `body` and nothing else, so a
/// doctored `subject` (or `about`) column changes what a query returns and
/// does not change what `verify` recomputes, and the mismatch is then
/// visible by decoding, which is strictly better than having no queryable
/// columns at all.
///
/// `about` arrived after the table shipped (`plan-opslog.md` D1b). There is
/// no migration machinery for platform tables (`Pool::ensure_platform_tables`
/// runs `CREATE TABLE IF NOT EXISTS` on every boot and stops there), so the
/// column needs its own statement, `ALTER TABLE ... ADD COLUMN IF NOT
/// EXISTS`, idempotent the same way the table's own creation is. It is
/// nullable and defaults to nothing: a row written before this column
/// existed has no target to backfill, and null says exactly that rather
/// than a sentinel pretending to a value nobody recorded.
pub const SECEVENT_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$secevents\" ( \
  \"scope\" text NOT NULL, \
  \"idx\" bigint NOT NULL, \
  \"subject\" text NOT NULL, \
  \"subject_kind\" text NOT NULL, \
  \"op\" text NOT NULL, \
  \"kind\" text NOT NULL, \
  \"first_at\" bigint NOT NULL, \
  \"last_at\" bigint NOT NULL, \
  \"count\" bigint NOT NULL, \
  \"prev\" bytea NOT NULL, \
  \"hash\" bytea NOT NULL, \
  \"body\" bytea NOT NULL, \
  PRIMARY KEY (\"scope\", \"idx\") \
); \
ALTER TABLE \"$secevents\" ADD COLUMN IF NOT EXISTS \"about\" text; \
CREATE INDEX IF NOT EXISTS \"$secevents_subject\" \
  ON \"$secevents\" (\"scope\", \"subject\", \"last_at\"); \
CREATE TABLE IF NOT EXISTS \"$seccheckpoints\" ( \
  \"scope\" text NOT NULL, \
  \"upto\" bigint NOT NULL, \
  \"head\" bytea NOT NULL, \
  \"at\" bigint NOT NULL, \
  \"key_id\" text NOT NULL, \
  \"signature\" bytea NOT NULL, \
  PRIMARY KEY (\"scope\", \"upto\") \
)";

// From `ordo_exec::triggers`.
/// The batch, run and dead-letter tables.
///
/// Applied at startup alongside the rest, and for the reason `jobs.rs` gives
/// at length: `CREATE TABLE IF NOT EXISTS` takes a lock even when it does
/// nothing, so DDL inside an open transaction blocks every other transaction
/// running the same guard.
///
/// `$triggerruns` is the idempotence record, and its primary key is the
/// whole of §7's rule: "a run is keyed by **batch id × routine version** — a
/// debounced batch is one identity; redelivery is a no-op". `ON CONFLICT DO
/// NOTHING` on that key is what makes redelivery a no-op, and it is the
/// database enforcing it rather than a read-then-write a race could straddle.
///
/// A claim is a lease ([`crate::lease`], `docs/plan-run-claims.md` section 6).
/// `claimed_by`, `claim_attempt`, `spared`, `lost` and `rounds` came with it,
/// on tables that already held rows. `claimed` is no longer the truth: it is written for
/// replicas of the version before, which read nothing else, and
/// `$triggerruns_old_claims` finds the rows they claimed. It is empty once
/// every replica claims by lease, and goes with `lease::adopt`.
///
/// A replay moves a row of `$deadletters` back to `$triggerruns`. `claims` is
/// how often the run had been claimed, which a replay goes on from, because
/// the fence of a claim never goes down. `before_replay` is how many attempts
/// it had, which its next dead letter adds.
///
/// `$triggerdrains` is how far each listener's batches have read its
/// tenant's log. It is written in the batch's own transaction, and it stays
/// when the batch fires, so a drain that starts from an older position adds
/// nothing twice.
pub const TRIGGERS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$triggerbatches\" ( \
  \"space\" text NOT NULL, \
  \"listener\" text NOT NULL, \
  \"batch\" text NOT NULL, \
  \"first_at\" bigint NOT NULL, \
  \"last_at\" bigint NOT NULL, \
  \"ids\" text NOT NULL, \
  \"events\" text NOT NULL, \
  PRIMARY KEY (\"space\", \"listener\") \
); \
CREATE TABLE IF NOT EXISTS \"$triggerdrains\" ( \
  \"space\" text NOT NULL, \
  \"listener\" text NOT NULL, \
  \"position\" bigint NOT NULL, \
  \"last\" text NOT NULL, \
  PRIMARY KEY (\"space\", \"listener\") \
); \
CREATE TABLE IF NOT EXISTS \"$triggerruns\" ( \
  \"space\" text NOT NULL, \
  \"run_key\" text NOT NULL, \
  \"listener\" text NOT NULL, \
  \"payload\" text NOT NULL, \
  \"attempts\" int NOT NULL DEFAULT 0, \
  \"next_attempt\" bigint NOT NULL DEFAULT 0, \
  \"claimed\" boolean NOT NULL DEFAULT false, \
  PRIMARY KEY (\"space\", \"run_key\") \
); \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"claimed_by\" text; \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"claim_attempt\" int; \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"spared\" int NOT NULL DEFAULT 0; \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"lost\" int NOT NULL DEFAULT 0; \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"rounds\" int NOT NULL DEFAULT 0; \
ALTER TABLE \"$triggerruns\" ADD COLUMN IF NOT EXISTS \"before_replay\" int NOT NULL DEFAULT 0; \
CREATE INDEX IF NOT EXISTS \"$triggerruns_rounds\" \
  ON \"$triggerruns\" (\"rounds\") WHERE \"rounds\" > 0; \
CREATE INDEX IF NOT EXISTS \"$triggerruns_due\" \
  ON \"$triggerruns\" (\"next_attempt\", \"run_key\"); \
CREATE INDEX IF NOT EXISTS \"$triggerruns_old_claims\" \
  ON \"$triggerruns\" (\"space\", \"run_key\") \
  WHERE \"claimed\" AND \"claim_attempt\" IS DISTINCT FROM \"attempts\"; \
CREATE TABLE IF NOT EXISTS \"$deadletters\" ( \
  \"space\" text NOT NULL, \
  \"run_key\" text NOT NULL, \
  \"listener\" text NOT NULL, \
  \"payload\" text NOT NULL, \
  \"attempts\" int NOT NULL, \
  \"at\" bigint NOT NULL, \
  \"reason\" text NOT NULL, \
  PRIMARY KEY (\"space\", \"run_key\") \
); \
ALTER TABLE \"$deadletters\" ADD COLUMN IF NOT EXISTS \"claims\" int NOT NULL DEFAULT 0";

// From `ordo_exec::import`.
/// The old-id to new-id mapping `migration.md` §3 requires.
///
/// *"A persisted old-id → new-id mapping table is written during import:
/// queryable during the transition (redirects, foreign systems still
/// holding old keys, the dual-write bridge), deletable after."*
///
/// It is a platform table with a `$space` column, so `erase_space`'s sweep
/// finds it from `information_schema` without being told, and the drift
/// gate ignores it because an extra live table is not drift
/// (`crate::shape`).
///
/// The second unique index is not decoration. A minted row belongs to
/// exactly one source row, and a mapping that let two source ids claim one
/// minted id would make the ref rewrite ambiguous in the direction nobody
/// checks: every reference to either source id would resolve, to the same
/// row, silently.
pub const IMPORTMAP_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$importmap\" ( \
  \"$space\"    text NOT NULL, \
  \"import\"    text NOT NULL, \
  \"entity\"    text NOT NULL, \
  \"source_id\" text NOT NULL, \
  \"row_id\"    text NOT NULL, \
  PRIMARY KEY (\"$space\", \"import\", \"entity\", \"source_id\") \
); \
CREATE UNIQUE INDEX IF NOT EXISTS \"$importmap_minted\" \
  ON \"$importmap\" (\"$space\", \"import\", \"entity\", \"row_id\"); ";

// From `ordo_exec::overlay`.
/// **`$renames`**: the field renames a database is in the middle of
/// (increment 11a). A rename's step writes its row in the transaction that
/// adds the new column, after `LOCK TABLE "$renames" IN EXCLUSIVE MODE`.
/// Every write locks and reads the table first ([`renames_in`]), and keeps
/// both columns current
/// ([`MoveOverlay::for_renames`]).
///
/// Why a write can never miss a rename: the write's `ROW SHARE` lock is
/// taken before its snapshot, and the rename's `EXCLUSIVE` lock conflicts
/// with it.
/// A write that read the table before the rename holds its lock to its
/// commit, so the rename's new column is added after that row exists, and
/// the rename's copy reaches it. A write after the rename reads its row.
/// No node needs to have read anything: the database says.
///
/// A row leaves when the rename is reversed, or when its old column is
/// orphaned at a soak's close.
pub const RENAMES_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$renames\" ( \
  \"entity\" text NOT NULL, \
  \"from\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"column\" text NOT NULL, \
  \"version\" text NOT NULL, \
  PRIMARY KEY (\"entity\", \"from\") \
)";

// From `ordo_exec::overlay`.
/// **`$fills`**: the fills a shared database is in the middle of
/// (increment 11b part 4). A move on the deployment's own database that
/// fills a field (B2, a new required field; B5, an optional field made
/// required) records each fill here, under `"$renames"` in `EXCLUSIVE`
/// mode, before its copy starts. Every write already holds `"$renames"` in
/// `ROW SHARE` mode from its first statement, reads this table under the
/// same fence ([`fills_in`]), and, while its version does not require the
/// field, sets the column by the fill's mapping on every row it wrote
/// ([`MoveOverlay::for_database`]). So every space there, whatever version
/// it serves, keeps the new column current, as `$renames` keeps a rename's.
///
/// - `sql`: what the column is set to, over the row's own columns (a B5
///   fill keeps what the row holds: `coalesce`).
/// - `from`, `to`: the step's versions, named when a write breaks `to`'s
///   `required`.
///
/// The row leaves when the step's soaks there close together, after its
/// `NOT NULL` lands.
pub const FILLS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$fills\" ( \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"column\" text NOT NULL, \
  \"sql\" text NOT NULL, \
  \"from\" text NOT NULL, \
  \"to\" text NOT NULL, \
  PRIMARY KEY (\"entity\", \"field\") \
)";

// From `ordo_exec::overlay`.
/// **`$held`**: the checks a new version adds that a shared database holds
/// to its close (increment 11b, `plan-backfill-dual-writes.md` §4). A move
/// on a database several spaces share records each one here, under
/// `"$renames"` in `EXCLUSIVE` mode, before its expand, as a fill records
/// itself ([`FILLS_DDL`]). Every write there reads it under the same fence
/// ([`held_in`]), so a space still on the version before is held to the
/// check on each row it writes, and refused by name, rather than leaving a
/// row the close would refuse. The row leaves when the check lands.
///
/// `holds` is SQL over the row's own columns in `"<entity>"`; `rule` and
/// `field` are the words a refusal uses.
///
/// **A required field that became optional** (B6) is recorded here too,
/// with the rule [`RELAXED_RULE`] and the name `<column>$required`: the
/// column lost its `NOT NULL`, and a version that requires the field is
/// still held to it, by the host. This row stays until a version requires
/// the field again. The load gate reads it ([`crate::Pool::live_drift`]).
pub const HELD_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$held\" ( \
  \"entity\" text NOT NULL, \
  \"name\" text NOT NULL, \
  \"holds\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"rule\" text NOT NULL, \
  \"from\" text NOT NULL, \
  \"to\" text NOT NULL, \
  PRIMARY KEY (\"entity\", \"name\") \
)";

/// The `rule` of a `$held` row that records a relaxed column (B6).
pub const RELAXED_RULE: &str = "became optional";

/// What a relaxed column's `$held` row is named after its column.
pub const RELAXED_SUFFIX: &str = "$required";

// From `ordo_exec::overlay`.
/// **`$seals`**: the sealed backfills a database is in the middle of
/// (increment 13): a field being sealed (B7), or a sealed field gaining its
/// blind index (B8). Recorded the way a rename is ([`RENAMES_DDL`]): the
/// step's expand takes `"$renames"` in `EXCLUSIVE` mode, adds the column
/// the worker fills, and writes the row here, in one transaction. Every
/// write already holds `"$renames"` in `ROW SHARE` mode from its first
/// statement, so it reads this table under the same fence
/// ([`seals_in`]) and fills the column for every row it wrote
/// ([`apply_seals`]), in its own transaction, with its own key custody.
///
/// - `kind` `seal`: `target` (a `bytea` beside the plaintext) holds the
///   row's `source` (the plaintext column) sealed at its row. Written by a
///   version that declares the field plaintext.
/// - `kind` `index`: `target` (`<field>$bidx`) holds the blind index of the
///   value sealed in `source`. Written by a version that declares the field
///   sealed and not indexed.
/// - `kind` `reindex` (B10): `target` (`<field>$bidx$next`) holds the blind
///   index of the value sealed in `source` under the coming normalization.
///   Written by every version that declares the field sealed: the one
///   before computes its own index under the normalization it declares.
///
/// `normalize` is the normalization an `index` or `reindex` target is
/// computed under (`lower`, or empty for none). Null on a row recorded
/// before the column existed: the writer's own declaration is used then.
/// [`SEALS_NORMALIZE_DDL`] adds it to a table made before it.
///
/// - `kind` `kept` (B10 after its end): `target` (`<field>$bidx$prev`)
///   holds the index under the normalization the row records, the one the
///   step replaced; `live` the one the field's own index is under. Written
///   by every sealed writer until the column is pruned; a rollback trades
///   it back in.
///
/// The row leaves in the transaction that lands the step's end (the
/// plaintext dropped, or the index made `NOT NULL`), under the same
/// exclusive lock.
pub const SEALS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS \"$seals\" ( \
  \"entity\" text NOT NULL, \
  \"field\" text NOT NULL, \
  \"kind\" text NOT NULL, \
  \"source\" text NOT NULL, \
  \"target\" text NOT NULL, \
  \"version\" text NOT NULL, \
  \"normalize\" text NULL, \
  PRIMARY KEY (\"entity\", \"field\", \"kind\") \
)";

// ── the sign-in directory ─────────────────────────────────────────────
//
// Read and written by `ordo_signin::principal_directory`, which re-exports
// each name at its old path.

/// Each minted principal, once.
pub const PRINCIPAL_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$principal" (
  "id"         text   NOT NULL,
  "kind"       text   NOT NULL,
  "display"    text   NOT NULL,
  "created_at" bigint NOT NULL DEFAULT 0,
  PRIMARY KEY ("id")
)"#;

/// Which authenticator names which principal.
///
/// `authenticator` is the primary key, which is what makes "an
/// authenticator names at most one principal" a constraint rather than a
/// check the caller remembers to run first. There is no foreign key to
/// `$principal`: both tables live in the same control database, but the
/// platform's other durable tables (`$credential`, `$sessionrevocation`)
/// take the same posture of plain columns with the check done in the
/// store, and a cross-table constraint here would buy nothing a
/// `principal()` read before every write does not already buy.
pub const AUTHENTICATOR_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$authenticator" (
  "authenticator" text   NOT NULL,
  "principal"     text   NOT NULL,
  "linked_at"     bigint NOT NULL DEFAULT 0,
  PRIMARY KEY ("authenticator")
)"#;

/// The columns recovery adds to `$authenticator`
/// (`plan-passkey-recovery.md` §7, §4.2). Each has a default that reads as an
/// ordinary link, so a row written before they existed is one. Added with
/// `ADD COLUMN IF NOT EXISTS` after the table, so a database that already
/// holds the table gains them at the next boot.
pub const AUTHENTICATOR_RECOVERY_DDL: [&str; 4] = [
    r#"ALTER TABLE "$authenticator" ADD COLUMN IF NOT EXISTS "presence_not_before" bigint NOT NULL DEFAULT 0"#,
    r#"ALTER TABLE "$authenticator" ADD COLUMN IF NOT EXISTS "recovered_case" text NOT NULL DEFAULT ''"#,
    r#"ALTER TABLE "$authenticator" ADD COLUMN IF NOT EXISTS "retired_case" text NOT NULL DEFAULT ''"#,
    r#"ALTER TABLE "$authenticator" ADD COLUMN IF NOT EXISTS "retired_until" bigint NOT NULL DEFAULT 0"#,
];

/// When the person deleted the account (owner ruling 2026-10-06: an account
/// is marked deleted and kept). Zero is a live account. Added after the
/// table, so a database that already holds it gains the column at boot.
pub const PRINCIPAL_DELETED_DDL: &str =
    r#"ALTER TABLE "$principal" ADD COLUMN IF NOT EXISTS "deleted_at" bigint NOT NULL DEFAULT 0"#;

/// The sweep an unlink or a last-authenticator count runs by principal.
pub const AUTHENTICATOR_INDEX_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS "$authenticator$principal"
    ON "$authenticator" ("principal")"#;

/// The first completed sign-in of each principal, written by
/// `DirectoryStore::note_sign_in` (`ordo-signin`) on the one path every
/// sign-in takes (`ordo_identity::sign_in`). Tenant deletion reads it to
/// tell a person who used their identity from one nobody ever held
/// (`plan-enrolment.md` E7).
pub const SIGNEDIN_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$signedin" (
  "principal" text   NOT NULL,
  "first_at"  bigint NOT NULL DEFAULT 0,
  PRIMARY KEY ("principal")
)"#;

/// Every statement that makes the directory's tables, in order. The shape
/// gate's shadow takes them too when a program reads a peer
/// (the host's `shape`), since `$caller` there joins `$authenticator`.
pub fn directory_ddl() -> impl Iterator<Item = &'static str> {
    [PRINCIPAL_DDL, PRINCIPAL_DELETED_DDL, AUTHENTICATOR_DDL]
        .into_iter()
        .chain(AUTHENTICATOR_RECOVERY_DDL)
        .chain([AUTHENTICATOR_INDEX_DDL, SIGNEDIN_DDL])
}
