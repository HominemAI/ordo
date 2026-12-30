//! **`Versions`: the one client for stored versions and the pins**
//! (`plan-versions.md` §1.8, AGENTS.md rule 9, owner 2026-10-23).
//!
//! Everything that reads or writes `$artifacts`, `$builds`,
//! `$activations`, a tenant's pin (`$spaces.version`, `$spaces.pin_epoch`),
//! `$pins` or `$moves` goes through [`Versions`]. Its one error is
//! [`VersionRefusal`], and [`VersionRefusal::to_exec_error`] is the one
//! place it becomes an answer at the door.
//!
//! `ordo_exec::registry` stays the SQL layer beneath it for the registry's
//! own tables. The pins' SQL lives here, because nothing below `ordo-host`
//! knows what a tenant is.
//!
//! # The pin, increment 2
//!
//! A pin is the version a tenant is served (§1.3). This increment records
//! pins and does not route on them: the door still serves the one loaded
//! version, and increment 3 makes the pin pick it.
//!
//! - **Every tenant is pinned to the active version.** An activation
//!   re-pins every tenant that is `provisioning`, `active` or `paused`, in
//!   the activation's own transaction. A `failed` or `reaped` tenant serves
//!   nothing and keeps the pin it had.
//! - **A new tenant** is pinned when its row is written, cause
//!   `new_tenant`, to `versions.new_tenant` when set and to the active
//!   version otherwise (owner, 2026-11-02, D14).
//! - **A tenant made before pins** has none. [`Versions::backfill`] pins it
//!   to the active version at boot, cause `backfill`.
//! - Each pin change sets `$spaces.version`, adds 1 to `pin_epoch`, and
//!   appends a `$pins` row, in one transaction.
//!
//! A space the deployment owner named and attached by hand, with no
//! `$spaces` row, has nowhere to hold a pin and is not pinned. It is
//! served the active version, as every space is until increment 3.
//!
//! # Labels, commits and names (increment 2, session 2)
//!
//! A person names a stored version by its name or by its order number,
//! `#4` ([`Versions::resolve`]). A version may carry a **label**, one line
//! of at most `limits.label_chars` characters, and the **git commit** of the
//! source it was applied from ([`Provenance`]). Neither is part of the
//! version's identity.
//!
//! # Revoking a version (increment 2b)
//!
//! Only the deployment owner marks a version revoked (D8, owner
//! 2026-11-02), with a reason, and may lift the mark again (owner
//! 2026-11-04, ask 20). Both acts are rows in `$revocations`, append-only,
//! with actor, reason and time. A version is revoked when its newest row
//! is a revoke.
//!
//! - A revoked version is refused as an activation or rollback target, as
//!   `versions.new_tenant` (when it is set and when a tenant is pinned), and as
//!   any pin target. Each refusal names the revoke and the command that
//!   lifts it ([`VersionRefusal::Revoked`]).
//! - Revoking the active version is refused unless the deployment owner
//!   names where its tenants go (ask 18). With it, the activation and the
//!   revoke are one transaction, and the pins move as any activation moves
//!   them. Ordo never picks the version.
//! - Tenants on a revoked version stay there until they move off it
//!   (below).
//!
//! # Moving off a revoked version (increment 3, session 2)
//!
//! Ruled 2026-11-05: no deadline. A tenant on a revoked version moves in
//! its maintenance window, or on demand; with neither it stays.
//! [`Versions::move_off_revoked`] is the one move, called by the window
//! sweep (`crate::revoked_moves`), by the deployment owner or a system
//! (`std.deployment.moveOffRevoked`), and by the tenant when the app
//! developer grants it (`std.space.moveOffRevoked`, off by default).
//!
//! The target is the app developer's choice, read in this order:
//!
//! 1. the tenant's own, set by [`Versions::set_move_target`]
//!    (`$move_targets`);
//! 2. the revoke's, `--move-to` on a version that is not active
//!    (`$revocations.move_to`);
//! 3. the active version.
//!
//! A target that is revoked is refused, never passed over for the next:
//! Ordo picks nothing the developer did not choose beyond the default.

// This file holds only the module list and the re-exports. The files below
// name each other's items through `use super::*`; an item defined here would
// put every one of them in one dependency cycle (`scripts/dep-graph`).
mod client;
mod moves;
mod names;
mod pin_lock;
mod pins;
mod refusal;
mod restore;
mod revocations;
mod settings;
mod stored;

pub use ordo_exec::registry::{Activated, Activation, Applied, Artifact, Revision, DEPLOY_CHANNEL};

pub use crate::pin_tables::{ensure_build_tables, ensure_pin_tables};

pub use client::Versions;
pub use moves::{Move, MovePhase, MovePlan, MoveTarget, MovedOff, TargetSource};
pub use names::{
    check_git_commit, check_label, check_reason, short_commit, utc_minute, version_order,
    Provenance, MAX_COMMIT_CHARS,
};
pub use pin_lock::{PINS_CHANNEL, PIN_LOCK_NS};
pub(crate) use pins::{build_of_in, open_rollout_in};
pub use pins::{
    pins_reconcile_from_env, Pin, PinCause, PinChange, RestorePin, NOT_IN_A_BUILD, PINS_RECONCILE,
    PINS_RECONCILE_DEFAULT, PINS_RECONCILE_ENV, PINS_RECONCILE_SETTING, SYSTEM_ACTOR,
};
pub use refusal::{Remedy, VersionRefusal};
pub use restore::RestoreHold;
pub use revocations::{
    Removal, Revocation, RevokeAct, Revoked, RevokedPin, RevokedVersion, MAX_REVOKED_TENANTS,
};
pub use settings::{
    check_guard, guard_form, guard_secs, new_tenant_from_env, parse_bytes, AtCapacity,
    ServedPolicy, SettingChange, SettingSet, VersionSetting, VersionSettings, AT_CAPACITY_SETTING,
    DEFAULT_IDLE_EVICT_SECS, DEFAULT_MAX_CONCURRENT_LOADS, DEFAULT_MAX_LOADED,
    DEFAULT_MEMORY_BUDGET, DEFAULT_MIN_RESIDENCY_SECS, DEFAULT_RESTORE_WINDOW_SECS,
    DEFAULT_WAKE_WAIT_SECS, IDLE_EVICT_SETTING, MAX_CONCURRENT_LOADS, MAX_CONCURRENT_LOADS_SETTING,
    MAX_LOADED_SETTING, MAX_MAX_LOADED, MAX_SETTING_HISTORY, MAX_WAKE_WAIT_SECS,
    MEMORY_BUDGET_SETTING, MINIMUM_ENV, MINIMUM_SETTING, MIN_MEMORY_BUDGET, MIN_RESIDENCY_SETTING,
    NEW_TENANT_ENV, NEW_TENANT_SETTING, RESTORE_WINDOW_SETTING, SERVED_ENV, SERVED_SETTING,
    WAKE_WAIT_SETTING,
};
pub(crate) use stored::{record_named, stored_named, SETTINGS_DDL};
