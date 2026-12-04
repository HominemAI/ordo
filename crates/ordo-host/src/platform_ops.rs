//! 8r — the platform-op path, and `std.space.callersOf` on it.
//!
//! # The decision this module is, stated
//!
//! Every [`ordo_api::OpSpec`] this deployment serves is derived from the
//! **compiled registry**: `ordo_schema` walks a program's declarations,
//! `ordo_plan` bounds them, and `crate::build_specs` projects the result.
//! `std.space.*` cannot come from there. Its ops read the access engine's
//! **runtime state** — memberships, the space's profile, the grant registry
//! — which no program declares, no planner can bound, and no schema
//! describes. `ordo_schema::derive_std` says so in terms and declines to
//! invent a mechanism, which is why 8r stayed open after its blocker was
//! removed.
//!
//! The decision here is: **a platform op is a second *source* of specs, not
//! a second kind of op.** One `OpSpec`, hand-written because there is
//! nothing to compile it from, registered into the same registry the door
//! dispatches on, and executed through the same [`ordo_api::OpExecutor`]
//! trait. Everything downstream is untouched and gets these ops for free —
//! the access check, the `$space` bind, the parameter binder, the version
//! headers, the uniform refusal envelope, the scoped catalog, idempotency,
//! the metered executor. Nothing here re-implements any of it, and nothing
//! here may.
//!
//! Two mechanical choices follow from that and are worth naming, because
//! both were the alternative that looked cheaper:
//!
//! - **Not a second router.** `crate::serve` mounts a second router for the
//!   deployment's own surfaces (`/health/deep`, `/metrics`, the catalog),
//!   and `callersOf` could have been a route there. It must not be: those
//!   are surfaces *about* the deployment, reached by reserved names outside
//!   the op namespace. `std.space.callersOf` is an **op** — it is named in
//!   the std library, it takes a parameter, it returns rows, it belongs in
//!   a caller's catalog, and a capability grant must be able to name it in
//!   order to be refused. A route would have none of that and would need
//!   its own copy of every check.
//! - **Not a second registry.** [`specs`] is merged into the one
//!   [`crate::deploy::Deployment`] holds, so the catalog publishes these
//!   ops, `/health/ready`'s canary sees them, and a hot swap cannot leave
//!   the door and the executor disagreeing about them. They live on the
//!   `Deployment` rather than inside a `Loaded`, which says the true thing:
//!   **a platform op is not part of a program version and does not change
//!   when one is swapped.**
//!
//! # The door this opens for the rest of `std.space.*`
//!
//! `std-library.md` §3 lists more of them — the membership and profile
//! administration commands. Adding one is: a spec in [`specs`], an arm in
//! [`PlatformOps::execute`], and a grant in `crate::deployment_engine`.
//! The collision refusal, the manifest, the catalog entry and the wiring
//! are already here. Write ops will additionally need a command group and a
//! chain append, which is the part this module deliberately does not
//! pretend to have solved: `callersOf` is a read, and a read is the honest
//! first member.
//!
//! # `callersOf`'s refusal rule, and the argument for it
//!
//! It returns **principals**. That makes it an enumeration surface, and two
//! enumeration oracles have already been found in this codebase, so the
//! rule is argued rather than assumed.
//!
//! What one call discloses, for one op: every member who can call it, every
//! group and override that gets them there, and **every capability grant
//! over it — whose it is, and which client it was consented to**. That last
//! part is not the space's data about itself. It is a list of the
//! third-party apps individual people have connected, which
//! `GrantRegistry::grants_of` describes as *"what a person is shown when
//! they ask what they have consented to"*. Showing Alice her own is a
//! feature; showing Bob hers is a different act.
//!
//! **The floor is manager, and it is enforced by the profile** —
//! `crate::deployment_engine` lists the op for [`Role::Manager`] and
//! [`Role::Owner`] and for nobody else.
//!
//! - *Not editor.* An editor can change data and cannot change who may call
//!   anything. The answer informs no act available to them, so what they
//!   would gain is a complete map of the space's privilege structure — the
//!   reconnaissance step, with the escalation left as an exercise. The same
//!   argument `deployment_engine` already makes for `/health/deep`: *"a
//!   manager who may edit data has no business reading either"*, one role
//!   down.
//! - *Not owner-only.* The manager is the role that **administers the
//!   answer** — §6's *"managers tighten and the engine obeys"*. An audit
//!   surface the administrator cannot read is one that pushes deployments
//!   to hand out owner, and a control that is too tight is a control people
//!   route around. Rule 4's stated value — *"a group grant that does not
//!   show up there silently breaks the model's best property"* — is a value
//!   to whoever maintains the grants, which is the manager.
//!
//! **And it is step-up gated**, which is where the token question is
//! answered. `security-logging-design.md` §5 pins that *"capability tokens
//! can never satisfy step-up, so step-up ops are structurally human-only"*,
//! and `AccessEngine::require_step_up`'s own doc names **full export** as
//! one of the things registered there. A dump of a space's entire access
//! control state, including everyone's connected apps, is export-class by
//! any reading. So:
//!
//! - a capability token is refused **whatever its allowlist says** — Alice
//!   may delegate Alice's authority, and Bob's consent record is not hers
//!   to delegate;
//! - the refusal is **not delegable away**: no client can lower an op's
//!   intrinsic step-up minimum (Z-003), and no profile edit can either,
//!   because step-up is checked after inclusion and separately from it.
//!
//! Reusing step-up rather than inventing a "human-only" flag matters: the
//! platform has exactly one mechanism for *not delegable*, and a second one
//! would be a second thing to get right.
//!
//! # The fifth via, and what it adds to the disclosure
//!
//! The answer now also carries **delegations**: which principals are acting
//! on somebody else's behalf, and whose. That strengthens the manager floor
//! rather than weakening it — it is the most sensitive column, because a
//! delegation is a person's own consent to be acted for and reads as *"Ada
//! let this thing be her"*. It is also the column an audit most needs: a
//! delegated agent is invisible in the role, group and override columns by
//! construction, and would have been indexed under `token` if the four
//! words had been held to, which would send a manager to revoke a grant and
//! find the caller still there.
//!
//! It is **conjunctive** with the token column —
//! [`AccessEngine::callers_of`] emits it only for an agent that also holds a
//! live grant listing the op — so the surface never names a caller the door
//! would refuse.
//!
//! # The number of new refusal classes is zero, on purpose
//!
//! Every refusal above is the door's, and the door has one answer:
//! `access_denied`, identical for an op you may not call and an op that does
//! not exist (`api-engine-design.md` §4.1). A new class minted for *"you are
//! not a manager"* or *"tokens may not read this"* would itself be the
//! oracle — it would tell a prober which wall they hit. So there is no new
//! class, and that is the design rather than an omission.
//!
//! The one refusal this module raises itself is about the **argument**:
//! `callersOf($op)` where `$op` is not in the asker's own scoped catalog
//! answers [`ErrorCode::NotFound`], whose documented meaning is already
//! exactly this — *"does not exist — or exists outside the caller's read
//! view, which answers the same way, because you learn a row exists only if
//! you may read it"*. A name nobody registered and a name the asker may not
//! call are one answer, so the parameter enumerates nothing. It is
//! deliberately **not** an empty result: an empty answer for an op that
//! does have callers is the lie-by-omission that kept 8r closed.

mod dispatch;
mod executor;
mod gates;
mod handles;
mod manifest;
mod specs;

pub use executor::PlatformExecutor;
pub use gates::{default_roles, is_platform_op, manager_reachable, owner_only};
pub use handles::PlatformOps;
pub use manifest::{manifest, manifests};
pub use specs::specs;

use crate::deploy::{Deployment, LoadRefusal, PlatformCatalogue, Verified};
use std::sync::Arc;

/// This build's whole platform catalogue, for a [`Deployment`] that serves
/// some or all of it: every spec, whose names are reserved, and their
/// manifests.
pub fn catalogue() -> PlatformCatalogue {
    PlatformCatalogue {
        specs: specs(),
        manifests: manifests(),
    }
}

/// The deployment's constructors that serve platform ops, each handing in
/// this build's [`catalogue`].
impl Deployment {
    /// [`Deployment::boot_serving`] with this build's catalogue.
    pub fn boot_with_platform_ops(
        verified: Verified,
        platform: Vec<ordo_api::OpSpec>,
    ) -> Result<Arc<Deployment>, LoadRefusal> {
        Deployment::boot_serving(verified, platform, catalogue())
    }

    /// [`Deployment::empty_serving`] with this build's catalogue.
    pub fn empty_with_platform_ops(
        space: ordo_crypto::SpaceId,
        pool: ordo_exec::Pool,
        keys: Arc<dyn ordo_crypto::KeyProvider>,
        platform: Vec<ordo_api::OpSpec>,
    ) -> Result<Arc<Deployment>, LoadRefusal> {
        Deployment::empty_serving(space, pool, keys, platform, catalogue())
    }

    /// [`Deployment::pinned_serving`] with this build's catalogue.
    pub fn pinned_with_platform_ops(
        version: impl Into<String>,
        fixture: Arc<ordo_conformance::Fixture>,
        exec: ordo_exec::Executor,
        platform: Vec<ordo_api::OpSpec>,
    ) -> Result<Arc<Deployment>, LoadRefusal> {
        Deployment::pinned_serving(version, fixture, exec, platform, catalogue())
    }
}

/// `std.space.callersOf($op: text)` — every principal currently able to call
/// `$op` in the bound space, with the *via* that gets them there.
pub const CALLERS_OF: &str = "std.space.callersOf";

/// `std.person.tenants`: the tenants the caller is a member of, with the
/// role held in each (owner ruling, 2026-09-29: *a person may see the list
/// of their own tenants*).
///
/// **A platform op scoped to the caller, not an auth route.** The door has
/// one pipeline (access check, catalog, metering, the single refusal) and a
/// route beside it would need its own copy of each, in `auth.rs` or
/// `serve.rs`. The op takes no parameter, so nothing can name another
/// person: the principal is the one the door proved. It runs in any tenant
/// the caller belongs to and the answer is about none of them in particular;
/// the tenant it ran in learns only that the person called an op, as it
/// learns of any call, and never the other tenants named in the answer.
/// Every role may call it and it asks for no presence: it is the person's
/// own information, and a password session may read it.
pub const MY_TENANTS: &str = "std.person.tenants";

/// Ops that answer about the caller and act on no space. The engine gives
/// them to every role and does not put them behind step-up.
pub fn person_scoped(name: &str) -> bool {
    name == MY_TENANTS
}

pub use crate::deployment_ops::PLATFORM_VERSION;
