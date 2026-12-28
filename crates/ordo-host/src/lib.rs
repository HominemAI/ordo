//! Stage 7 — the wiring crate: `ordo-api`'s traits fulfilled by the real
//! compiler and the conformance execution tier.
//!
//! `ordo-api` deliberately depends on no sibling crate; this crate is the
//! other half of that bargain. It derives every [`OpSpec`] from the
//! registered program (never hand-written — the manifest IS the compiler's
//! output), executes reads through the bound-and-planned pipeline and
//! writes through the Stage-5 write protocol, and answers the door's
//! access question from platform membership.
//!
//! Both paths run on F5's executor. Reads: pooled `tokio-postgres`, venue
//! gate at the plan, canonical decode by declared output type. Writes: the
//! Stage-5 protocol under ONE transaction — `FOR UPDATE` on the addressed
//! row, preconditions and mutations sharing a snapshot, commit on success
//! and abort on any refusal (AA-004, closed).
//!
//! Reads page by keyset over the plan's own total order: the executor
//! mints the cursor keys, the API layer MACs them into an opaque token
//! bound to space, op, and principal. A cursor is minted only when the
//! page came back full — the alternative is a second count query to say
//! "no more", which pages nobody asked for.
//!
//! Honestly absent: tokens are the conformance `member:<id>` form rather
//! than a verified credential (`ordo-identity`'s claim engine wires in
//! when sessions exist).
//!
//! # The deployment, assembled
//!
//! Four things a deployment has that a wiring crate did not:
//!
//! - [`deploy`] — the **swap seam**. One `Loaded` version behind one lock,
//!   holding the fixture, the executor, the specs and the shape report
//!   together so a hot swap moves all of them or none, and typed so that
//!   only a gated candidate can be installed.
//! - [`shape`] — the **load gate**. Every registered op's inferred shape is
//!   verified against what Postgres reports for it, and a mismatch refuses
//!   the boot. Nothing here can be served without a [`shape::ShapeReport`],
//!   and the only way to get one is to pass.
//! - [`serve`] — the deployment's own HTTP surface: `/health/live`,
//!   `/health/ready`, an access-controlled `/health/deep`, the scoped
//!   catalog in both renderings, and access-controlled metrics. A second
//!   router merged alongside `ordo-api`'s generated one, for the reasons in
//!   that module's doc.
//! - [`invalidation`] — the LISTEN half of `?live=1`, so a subscriber on
//!   one node sees another node's commits.
//! - [`metrics`] — the counter substrate the two mandatory security alerts
//!   need, with its limits written down.

mod access;
pub mod account_removal;
pub mod auth;
pub mod blob;
pub mod bucket_ops;
mod busy_database;
pub mod command_log_ops;
pub mod delegable;
pub mod delegation;
pub mod deployment_access;
pub mod direct_uses;
pub mod directory;
mod engine;
pub mod evolution_ops;
mod executor;
pub mod first_program;
pub mod fleet;
pub mod fn_runs;
pub mod functions;
pub mod grant_key_browsers;
pub mod grant_key_ops;
pub mod grants;
pub mod link_password;
pub mod mail;
mod member_access;
pub mod own_download;
pub mod pause;
pub mod peer_door;
pub mod peer_ops;
pub mod person_seats;
pub mod platform_ops;
pub mod presence;
pub mod proxy;
pub mod public;
pub mod quotas;
mod recovery_roles;
mod refine_call;
pub mod registrations_ops;
pub mod routines;
pub mod runtime;
pub mod secrets;
pub mod security_key;
pub mod serve;
pub mod settings;
pub mod settings_declared;
pub mod settings_needed;
pub mod share_accept;
pub mod share_links;
pub mod share_ops;
pub mod signin_ops;
pub mod sinks;
pub mod stale_grace;
pub mod supervisor;
pub mod tenant_erased_ops;
pub mod tenant_ops;
pub mod tenant_touches;
pub mod tightened;
pub mod trigger_runs;
mod woken;
pub mod worker;
pub mod workers;

// The operation surfaces over `ordo-evolution` and `ordo-signin` live in the
// folders `evolution_ops` and `signin_ops`; the old paths stay so no caller
// changes.
pub use evolution_ops::{apply_op, branch_ops, clone_ops, deploy_ops, pin_stream, promotion_ops};
pub use signin_ops::{
    admission_ops, consent, console_key_ops, credential_ops, identity_ops, invite_ops, member_ops,
    people_ops, profile_ops, recovery_hold, self_serve_ops, tenant_provider_ops,
};
pub use tenant_ops::{
    exit_ops, provision, reap_op, release_check, release_ops, tenant_forward, tenant_setup,
};

/// Recovery: the lower half in sign-in, and the door's reader of roles,
/// which is wiring.
pub mod recovery {
    pub use crate::recovery_hold::roles_from;
    pub use ordo_signin::recovery::*;
}

// Sign-in is the crate `ordo-signin` (plan-host-split.md, "Auth"); the
// old paths stay so no caller changes.
pub use ordo_signin::{
    access_template, ceremonies, contact_email, credentials, email_code, enrolment, federation,
    guess_limits, identity_keys, identity_removal, layered_limits, oidc, passkeys, pgsync,
    principal_directory, recovery_codes, recovery_settings, renewal, second_factor_store,
    second_factors, session_policy, sessions, store_failure, tenant_identities, tenant_origins,
    tickets,
};

// Evolution is the crate `ordo-evolution` (plan-host-split.md,
// "Evolution"); the old paths stay so no caller changes.
pub use ordo_evolution::{
    apply_refused, backfill, backups, change_lock, deployment_ops, dual_writes, environments,
    every_tenant, evolve, evolve_settings, external_check, grant_kills, grant_names, input_caps,
    op_catalog, op_changes, orphan_ops, precheck, prev_offer, rehearsals, revoked_moves,
    rollout_strategies, rollouts, schema_apply, step_door, tenant_builds, tenants, version_removal,
    versions, versions_diff, window_ops, windows,
};

// Observability is the crate `ordo-metrics` (plan-host-split.md,
// "Observability"); the old paths stay so no caller changes.
pub use ordo_metrics::{decrypt_seen, metrics, node_status, observed_cost};

// Federation is the crate `ordo-peer` (plan-host-split.md, "Federation");
// the old paths stay so no caller changes. The granter's door
// (`peer_door`) and the peer ops (`peer_ops`) stay here.
pub use ordo_peer::{
    grantee_grants, peer_client, peer_key, peer_reads, peer_settings, peer_uses, peer_watch,
    space_grantees,
};

// The security stream is the crate `ordo-secstream` (plan-host-split.md,
// "Security stream"); the old paths stay so no caller changes.
// `tightened` stays here: it builds the boot's refusal.
pub use ordo_secstream::{attest, attest_ops, attestdrain, boot_record, secdrain, security_record};

// What a replica holds of its deployment is the crate
// `ordo-deployment-core` (owner, 2026-12-04, board `deployment-core-crate`;
// plan-host-split.md); the old paths stay so no caller changes.
pub use ordo_deployment_core::{deploy, invalidation, pause_state, shape, spaces};

// The durable replay cache is part of `ordo-exec`, with op writes (owner,
// 2026-12-04); the old path stays so no caller changes.
pub use ordo_exec::replay_cache as replay;

pub use ordo_evolution::op_catalog::{
    build_specs, cost_class, grant_pins, manifest, manifests, op_pin, syncability,
};
pub(crate) use ordo_evolution::op_catalog::{count_pair, param_ty_of};

/// Security levels: the levels and the situations in sign-in; which op falls
/// in which situation in the op families (`platform_ops::families`), over
/// sign-in's table for the ops no family declares yet.
pub mod security_level {
    pub use crate::platform_ops::families::{asks_for_op, situation_of};
    pub use ordo_signin::security_level::*;
}

/// Admission: the policy in sign-in, the op surface in the host
/// (`admission_ops`). One path for both, so no caller changes.
pub mod admission {
    pub use crate::admission_ops::*;
    pub use ordo_signin::admission::*;
}

/// Console keys: the store and sign-in in sign-in, the ops and where a
/// console session may go in the host (`console_key_ops`). One path for
/// both, so no caller changes.
pub mod console_keys {
    pub use crate::console_key_ops::*;
    pub use ordo_signin::console_keys::*;
}

/// API keys under a grant: the record in federation, the ops in the host
/// (`grant_key_ops`). One path for both, so no caller changes.
pub mod grant_keys {
    pub use crate::grant_key_ops::*;
    pub use ordo_peer::grant_keys::*;
}

/// Self-serve provisioning: the setting and its store in sign-in, the op,
/// the boot seeding and the sign-up hook in the host (`self_serve_ops`).
/// One path for both, so no caller changes.
pub mod self_serve {
    pub use crate::self_serve_ops::*;
    pub use ordo_signin::self_serve::*;
}

/// Tenant-owned sign-in providers: the settings, the rows, the sealed
/// secret, the built providers and the originating-admin check in sign-in;
/// the ops, the tenant's database and the arrival in the host
/// (`tenant_provider_ops`). One path for both, so no caller changes.
pub mod tenant_providers {
    pub use crate::tenant_provider_ops::*;
    pub use ordo_signin::tenant_providers::*;
}

/// The registration sweep: the sweep and identity removal in sign-in, the
/// supervised worker in the host (`registrations_ops`). One path for both,
/// so no caller changes.
pub mod registrations {
    pub use crate::registrations_ops::*;
    pub use ordo_signin::registrations::*;
}

/// A deleted tenant's database: its end in evolution, beside the tenant
/// registry, the retrying worker in the host (`tenant_erased_ops`). One
/// path for both, so no caller changes.
pub mod tenant_erased {
    pub use crate::tenant_erased_ops::*;
    pub use ordo_evolution::tenant_erased::*;
}

/// The branches: the record in evolution, the ops in the host
/// (`branch_ops`). One path for both, so no caller changes.
pub mod branches {
    pub use crate::branch_ops::*;
    pub use ordo_evolution::branches::*;
}

/// The clones: what a clone is in evolution, the clone in and the ops in
/// the host (`clone_ops`). One path for both, so no caller changes.
pub mod clones {
    pub use crate::clone_ops::*;
    pub use ordo_evolution::clones::*;
}

/// The promotion gate: the gate in evolution, the op in the host
/// (`promotion_ops`). One path for both, so no caller changes.
pub mod promotion {
    pub use crate::promotion_ops::*;
    pub use ordo_evolution::promotion::*;
}

// The door's executor, its checkers, the engine's builders and the
// catalogue live in their own files; their items keep their root paths.
pub use access::{
    custody_gone, custody_probe, CustodyProbe, IdentityAccess, DELEGATION_GATE_OP, LIVE_GATE_OP,
    SHARE_GATE_OP,
};
pub use engine::{
    deployment_engine, deployment_engine_delegating, deployment_engine_pooled,
    engine_from_directory, engine_from_directory_served, engine_from_members,
    engine_from_members_delegating, engine_from_members_under, engine_from_members_with, Served,
    MEMBERS_SQL,
};
pub use executor::{
    classify, exec_failure, json_source_literal, refine_bind_refusal, text_source_literal,
    FixtureExecutor,
};
pub use member_access::MemberAccess;
pub use ordo_api::op_store_unavailable;
pub use ordo_evolution::catalog::{catalog, catalog_for, catalog_prose, interface_for};
pub use ordo_fault::Faulty;

// Modules name the program type as `crate::Fixture`.
use ordo_write::Fixture;

/// The space a deployment falls back to as **its own** when nothing
/// configured one.
///
/// The deployment's own space answers the narrow question D0 found: which
/// space the *reserved* surfaces authorize against
/// ([`serve::PlatformState::space`]). It is no longer "the space this host
/// serves", which is every space the process has custody and a membership
/// for, resolved per request by [`spaces::Spaces`]. `/metrics` names
/// principals across every space this process served and `/health/deep`
/// names the key provider and the database, so each is a deployment-wide
/// disclosure with exactly one space in it, and it is not one the caller
/// may name.
///
/// The conformance fixture's space is the default because the fixture is
/// what an unconfigured deployment is serving. A deployment states its own
/// with `ORDO_DEPLOYMENT_SPACE` ([`deployment_space`]) or by passing one to
/// [`serve::PlatformState::new`] directly.
pub const DEFAULT_SPACE: &str = ordo_write::FIXTURE_SPACE;

/// The deployment's own space, from the environment.
///
/// Configuration rather than a constant, because a binary that hard-codes
/// which tenant administers it is a binary that can only ever be deployed
/// once. Read at the point a deployment is assembled, never on the request
/// path: the request path has the door's binding and has no business
/// consulting this at all.
///
/// A set-but-unusable value is refused rather than defaulted. Falling back
/// would leave the process authorizing `/metrics` and `/health/deep`
/// against a tenant nobody chose while the operator believes it is
/// authorizing against the one they named, and that disagreement is
/// invisible from both ends.
pub fn deployment_space() -> Result<String, String> {
    match std::env::var("ORDO_DEPLOYMENT_SPACE") {
        Err(_) => Ok(DEFAULT_SPACE.to_string()),
        Ok(s) if ordo_api::well_formed_space(&s) => Ok(s),
        Ok(s) => Err(format!(
            "ORDO_DEPLOYMENT_SPACE is `{s}`, which is not a space id this door can \
             bind, so refusing to fall back to `{DEFAULT_SPACE}`"
        )),
    }
}
