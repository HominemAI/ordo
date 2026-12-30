//! Applying a program's schema to a deployment's database: the plan, the
//! probes, the class-A apply, and the first create.
//! `plan-schema-evolution.md` increments 1 and 2.
//!
//! # This belongs to the service
//!
//! Owner-ruled 2026-09-20: *"the apply belongs to the service as opposed to
//! a run from the client to the database."* So this module takes a
//! [`Pool`](ordo_exec::Pool) and a compiled [`Program`] and returns structured outcomes; it
//! reads no environment, prints nothing, prompts for nothing, and shells
//! out to nothing. `ordo apply` and `ordo evolve` (through the door) are callers
//! that parse arguments, render what comes back and set an exit code, and
//! they exist to confirm the logic and to test it. A hosted control plane
//! (checklist 18l) calls the same functions from behind an owner-gated
//! platform op, and adds the door: who may apply, from where, with which
//! actor attested rather than asserted.
//!
//! # What it does, in order
//!
//! 1. [`plan`]: compile nothing (the caller did), read the serving
//!    artifact and the live shape, classify every difference
//!    (`ordo_schema::diff`) and probe every class-C and class-B change
//!    (`ordo_exec::migrate`). Read-only.
//! 2. [`schema_state`]: is the target empty, a match, behind, or a
//!    registry over no tables?
//! 3. [`create_schema`]: a first apply against an empty target runs the
//!    whole DDL through the one path the platform already had for a fresh
//!    database, `ordo_exec::spacedb::apply_schema`, which
//!    `provision::prepare_target` runs for a space's own database.
//! 4. [`triage`]: for a deployed schema, decide per change the statements
//!    to send or the reason not to. Class A applies; a foreign key, an
//!    enum pin or a check onto a table that exists is added `NOT VALID`
//!    and validated as its own step; a unique applies when it constrains
//!    no existing data; everything else is refused by name with the
//!    increment that owns it.
//! 5. [`execute`]: tables and alters in one transaction, then each
//!    `VALIDATE CONSTRAINT` on its own, then each
//!    `CREATE INDEX CONCURRENTLY` on its own, read back for validity.
//! 6. [`record`]: a `$migrations` row and a deployment-scoped
//!    `SchemaMigration` security event, whether the apply landed or not.
//!
//! [`apply`] composes 1 through 6 into one call and one structured answer.
//!
//! # Constraints onto a table that exists (§3.7)
//!
//! `ALTER TABLE … ADD CONSTRAINT` takes an `ACCESS EXCLUSIVE` lock and, in
//! its plain form, scans every row under it. Added `NOT VALID` it takes the
//! lock for a moment and scans nothing; new writes are checked from then
//! on. `VALIDATE CONSTRAINT` then scans the existing rows under a `SHARE
//! UPDATE EXCLUSIVE` lock, which lets reads and writes continue. So a
//! foreign key, an enum pin or a check onto a table that exists is two
//! steps: the `NOT VALID` add inside the transaction with the other
//! alters, and the validate after it commits, on its own. A brand-new
//! table keeps its constraints inline: there is nothing to scan and nobody
//! to lock out.
//!
//! The plan's probe has already checked the rows, so validation fails only
//! when a row that breaks the constraint was written between the probe and
//! the add. Then the apply fails naming the constraint and the table, and
//! **drops the constraint again** ([`ExecFailure::Validate`]). The table
//! holds what the transaction committed and nothing of the constraint,
//! which is what the plan's reverse (drop what was added) leaves too, and
//! the next apply plans the constraint afresh: its probe names the rows.
//! Leaving a `NOT VALID` constraint in place was the alternative, and it
//! was refused because the live shape would read it as present and no
//! later apply would validate it.
//!
//! # The one rule beyond class A, recorded so it is a decision
//!
//! Increment 2 is *"class A only, refusing everything else by name"*. One
//! extension was taken and recorded in `corpus-rulings.md`: a class-C
//! constraint is applied when the table is empty, or when every column it
//! names arrives in this same apply and its probe is clean by
//! construction. Those constraints are the column's own declaration; a
//! fresh `CREATE TABLE` would have carried them, and a column that arrived
//! without its foreign key would be a column the artifact asserts and the
//! gate refuses. With the `NOT VALID` path built, that rule now decides
//! only uniques, which have no `NOT VALID` form: a unique over existing
//! rows is refused with its statement carried, until §3.7's index built
//! `CONCURRENTLY` and attached with `USING INDEX` is built.

pub use crate::name_refusal::NameRefusal;

// The schema of a live deployment is the pool's (`Pool::schema`,
// `ORDO_PG_SCHEMA`, `public` when unset). It was a constant here while
// `live_drift` compared the shadow against the literal `"public"`; the gate
// now asks the same pool, so a plan and the gate read one schema.

/// How many offending values a probe carries. Enough to recognise the shape
/// of the problem; not so many that the refusal scrolls past the verdict.
const SAMPLE: usize = 8;

/// The chunk the throughput measurement scans. The backfill's own unit of
/// work in increment 3, so the number means something there too.
const CHUNK: usize = 5_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

mod acl;
mod applying;
mod assessed;
mod choices;
mod conversions;
mod execution;
mod fail;
mod forward;
mod map;
mod migration_value;
mod naming;
mod planning;
mod probes;
mod program;
mod recording;
mod relax;
mod rename;
mod seal;
mod split_move;
mod state;
mod statement;
mod steps;
mod tree;
mod triaging;

pub use acl::gained_acl;
pub use applying::{
    all_safe, apply, apply_planned, apply_safe, apply_with, safe_changes_enabled,
    safe_changes_value, Applied, ApplyRefusal, ExecFailed, SafeApply, SAFE_CHANGES_SETTING,
};
pub use assessed::{Assessed, Freeze, Probe};
pub use choices::{Choices, CorrespondRule, Fill, FillMapping};
pub use conversions::places_unstated;
pub use execution::{
    execute, execute_with, ExecFailure, Executed, LockPolicy, LOCK_BACKOFF, LOCK_BACKOFF_MS,
    LOCK_RETRIES, LOCK_TIMEOUT, LOCK_TIMEOUT_MS, LOCK_TRIES,
};
pub use fail::SchemaFail;
pub use forward::{
    apply_everywhere, apply_everywhere_except_default, bring_forward, bring_forward_from,
    forward_target, record_version_if_behind, Everywhere, Forward, ForwardRefused, Forwarded,
    TargetApply, TenantApply,
};
pub use map::{map_step, stored_sql, unparsed, MapParts};
pub use naming::{
    active_schema, deployed_artifact, name_arrival, name_version, record_orphans, Naming,
};
pub use planning::{
    active_readers, assess, assess_with, plan, plan_with, plan_with_external, Plan,
};
pub use probes::probe;
pub use program::Program;
pub use recording::{
    check_held, execute_recorded, land_step, record, record_step, Landing, NotLanded, NotRecorded,
    Record, Sent,
};
pub use relax::{no_value_in, still_missing, NoValue};
pub(crate) use relax::{required_of, requires_what_is_optional};
pub use rename::{
    is_rename_record, land_entity_rename, link_reference_name, references_into, rename_field_steps,
};
pub use seal::{
    as_kept, kept_due_in, kept_index_column, kept_indexes, kept_indexes_due, kept_plaintext_column,
    reindex_column, reindex_end, restore_kept_indexes, seal_column, trade_kept, KeptIndex,
};
pub use split_move::{move_pick, unmatched};
pub use state::{create_schema, holds, schema_state, state_of, Created, NotHeld, SchemaState};
pub(crate) use statement::fence_step;
pub use statement::{Phase, Refused, Step};
pub use steps::{after_step, BackfillStep, Held, HeldKind, MapStep, ReverseSet, REVERSE_FILL_CODE};
pub(crate) use tree::trees_flat_in;
pub use tree::TreePlaces;
pub use triaging::{triage, triage_counted, triage_with, Triaged};
