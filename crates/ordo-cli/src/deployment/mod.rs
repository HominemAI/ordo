//! `ordo apply`, `ordo rollback`, `ordo deploys`, `ordo prune`,
//! `ordo verify`, `ordo checkpoint`, `ordo revert` — the deployment surface
//! (8i, 5f, 13b). `ordo migrate` is removed and only refuses, naming `ordo
//! evolve` (`crate::migrate::removed`).
//!
//! `check` and `plan` are deploy-time commands: they read `.ordo` files and
//! answer from the compiler alone. These three are the other half of the
//! tool. They talk to a **running deployment** (through its door, or its
//! database behind `--direct`), and they exist
//! because `verify_chain`, `checkpoint` and `revert_group` were all
//! implemented, all correct, and reachable from nothing but their own unit
//! tests. Undo is the platform's headline safety net; a safety net with no
//! handle is a claim, not a net.
//!
//! # Which way a command reaches the deployment
//!
//! Owner, 2026-11-05: *the CLI goes through the door.* Commands that change
//! or read a deployment go through its HTTP door (`--host`). The commands
//! that must work when no server can be up open the database from this
//! machine, and only behind an explicit `--direct`: `verify` is a cron job
//! that must run when the engine is refusing requests, and a verification
//! that can only be performed by the thing under suspicion is not a
//! verification; the key ceremonies run before a server can boot; `restore`
//! and `identity recover` run when the server cannot serve; the first
//! `apply` has no host to ask; `checkpoint` signs with a key kept apart from
//! the server on purpose (owner, 2026-12-29, "for now"). [`crate::direct`] holds the table of which is
//! which, and the record each `--direct` use leaves for the next boot.
//!
//! The cost is honest and worth stating: `ordo-cli` depends on
//! `ordo-exec`, so building the `ordo` binary builds the driver, the pool
//! and (transitively, because `ordo-exec` hosts the write protocol) the
//! conformance harness.
//!
//! # Exit codes, because a deployment owner's cron reads those and not prose
//!
//! | code | meaning |
//! |---|---|
//! | 0 | the command did what it says: verified, signed, reverted |
//! | 1 | the operation failed or was refused — unknown group, `access_guard`, `cas_miss`, no database |
//! | 2 | usage: a missing or unknown flag |
//! | 3 | **verification failed** — the chain is broken, or could not be read |
//! | 4 | **intact, and not all of it was read** — every hash holds, and some entries are in a form a newer Ordo wrote |
//! | 5 | the question could not be answered (`ordo triggers show`): the door did not answer, or the record cannot say |
//!
//! 3 is separate from 1 on purpose. "The chain at index 41 does not
//! recompute" and "I could not reach the database" must page different
//! people, and a cron job that only knows `!= 0` will treat a network blip
//! as evidence of tampering, cry wolf once, and be disabled.
//!
//! `TamperKind::Unreadable` exits 3 with the rest, and that is deliberate
//! too: `security-logging-design.md` is explicit that "I could not check"
//! and "it checks out" must not be the same value, so an unreadable entry
//! is a verification failure. The printed line says which kind it was.
//!
//! 4 is `ordo verify`'s alone (owner, 2026-12-26). It is not 0, so a script
//! cannot take "not understood" for "all clear", and not 3, because nothing
//! was altered. When one half of a run fails and the other is only unread,
//! the code is 3.

mod apply;
mod checkpoint;
mod checkpoint_keys;
mod clones;
mod connect;
mod dispatch;
mod door;
mod environments;
mod flags;
mod fleet;
mod outcome;
mod prune;
mod quota;
mod rehearsals;
mod restore;
mod revert;
mod rollback;
mod space;
mod usage;
mod verify;
mod version_changes;
mod version_lines;
mod version_settings;
mod versions;

pub(crate) use apply::{direct_peer_client, render_apply, served_version};
pub(crate) use connect::{connect, tenant_pool};
pub use dispatch::{run, run_with_input};
pub(crate) use door::{door_only, tenant_door, DOOR_FLAGS};
pub use flags::Flags;
pub use outcome::Outcome;
pub(crate) use version_lines::{labelled, numbered};
