//! The access engine's builders: from the `members` directory, the tenants'
//! profile changes and the deployment's policies, for one or many versions.

use std::sync::Arc;

use ordo_api::{OpKind, OpSpec};
use ordo_conformance::Pg;
use ordo_write::Fixture;

#[cfg(doc)]
use crate::provision;
use crate::{
    access_template, build_specs, clones, delegable, directory, op_pin, pause, platform_ops,
    presence, profile_ops, tenant_touches,
};

/// Build the deployment's access engine from the fixture: one membership
/// per platform member (their `role` column IS their role — the platform
/// entity is the directory), a profile per space (the app developer's
/// template, or reads to everyone and writes to editors and up where it
/// names nothing, with that space's own changes laid over it), and **every
/// op deployed with its Stage-8 manifest hash**.
///
/// That last part is the join that makes ops truth load-bearing: a
/// capability grant pins, **per op**, the manifest it consented to — its
/// hash, its field set, and its row-scope shape — so changing what an op
/// *touches or discloses* kills the grant until a human re-consents. A
/// guard that stopped applying is caught by the row-scope half, which is the
/// half `security-logging-design.md` §5's field-set-only form did not have
/// and which `definition-language.md` §8 shows is the one that matters.
/// Without it the catalog is a document; with it, it is an enforcement
/// input.
///
/// # Every space in the directory, not one
///
/// The membership query used to read `SELECT "id", "role" FROM "members"`
/// with no space predicate and grant every row it found membership in the
/// one space this host served. With one space that was merely redundant.
/// With many it is a cross-tenant grant: a principal whose only `members`
/// row is in space B would have been made a member of space A, at whatever
/// role B gave them, by the door itself. The predicate is now the `$space`
/// column and the loop sets a membership per `(space, principal)` and a
/// profile per space.
///
/// Each space's profile starts as the deployment's (the app developer's
/// template, [`access_template`]) and carries what that space changed
/// ([`profile_ops`], 27ah): a space loosening `std.E.get` to its viewers
/// (std-library §5 rule 3) is a profile command in that space alone.
///
/// Built from the table, so a space [`provision::provision_space`] created
/// is a space the next engine built from this function serves, with no
/// second path to registering one.
pub fn deployment_engine(f: &Fixture, pg: &Pg) -> Result<ordo_identity::AccessEngine, String> {
    // Directory: the platform's own members entity, read unguarded because
    // this IS the door, running before any caller is established. Ordered
    // by space then id so a rebuild is deterministic across every space it
    // finds rather than only within one.
    let rows = pg.query(MEMBERS_SQL)?;
    let mut tenant = profile_ops::TenantAccess::read_pg(pg)?;
    tenant.touches = tenant_touches::DoorTouches::read_pg(pg)?;
    engine_from_directory(
        f,
        &rows,
        &tenant,
        &presence::current(),
        &pause::current(),
        &delegable::current(),
        &access_template::current(),
    )
}

/// [`deployment_engine`] under an explicit delegable-ops policy
/// ([`delegable`]), in place of the one the deployment installed. For a
/// test that opens a delete to delegation without touching the process.
pub fn deployment_engine_delegating(
    f: &Fixture,
    pg: &Pg,
    delegating: &delegable::DelegablePolicy,
) -> Result<ordo_identity::AccessEngine, String> {
    let rows = pg.query(MEMBERS_SQL)?;
    let mut tenant = profile_ops::TenantAccess::read_pg(pg)?;
    tenant.touches = tenant_touches::DoorTouches::read_pg(pg)?;
    engine_from_directory(
        f,
        &rows,
        &tenant,
        &presence::current(),
        &pause::current(),
        delegating,
        &access_template::current(),
    )
}

mod members_sql;

pub use members_sql::MEMBERS_SQL;

/// The same engine, over the **pool** rather than over a `psql` fork.
///
/// This is what a deployable mounts, and the difference is not tidiness.
/// [`deployment_engine`]'s one directory read goes through
/// `ordo_conformance::Pg`, which executes by running the `psql` *binary*:
/// that would put an apt feed into the image that serves customer data, and
/// it is a blocking process spawn on every rebuild of the engine. Everything
/// else — the role mapping, the per-role profile, std ops being
/// registry-present and exposure-opt-in, the `deploy_op` manifest pins, the
/// reserved platform-op grants — is one body, shared, because that body is
/// where `std-library.md` §5's rules 2 and 3 are implemented and where the
/// capability pins that make ops truth enforceable are installed. Two
/// copies of it would be two answers waiting to differ about who may call
/// what.
///
/// [`deployment_engine`] is not deleted: the conformance suites call it
/// with a `Pg`, and rewriting them is not this change.
///
/// **The engine is built once and rebuilt on a swap**, so a membership
/// change takes effect at the next swap or the next restart rather than on
/// the next request. That is weaker than `IdentityAccess`'s own doc reads,
/// and the sentence there is true of its `now`-driven checks rather than of
/// this table. A refresh on the invalidation bus is the obvious fix and it
/// belongs to `ordo-identity`'s ownership of that state, not to the binary.
pub async fn deployment_engine_pooled(
    f: &Fixture,
    pool: &ordo_exec::Pool,
) -> Result<ordo_identity::AccessEngine, String> {
    // **A database nobody has run `ordo apply` against has no directory
    // table**, and that is not a failure to route around: the binary boots
    // into a no-program state (`Deployment::empty`) precisely so a fresh
    // deployment can be deployed to, and `members` is created by a
    // program's DDL. Asking the *schema* would not answer it — `members` is
    // a platform entity `ordo_schema` injects into every program, including
    // the empty one — so the question goes where the answer is.
    //
    // `to_regclass` rather than matching the error text, and the difference
    // is the whole point: a directory table that does not exist is an
    // un-applied deployment; a directory table that exists and will not
    // read is a failure, and stays one.
    //
    // With no directory the engine is built over an empty membership list,
    // which denies every token. Correct: there is no program to call
    // anything in, and `/health/ready` already names the two checks it
    // cannot pass.
    let applied = pool
        .table_exists("members")
        .await
        .map_err(|e| format!("members: {e}"))?;
    let (rows, tenant) = if applied {
        (
            pool.rows(MEMBERS_SQL)
                .await
                .map_err(|e| format!("members: {e}"))?,
            profile_ops::TenantAccess::read(pool)
                .await
                .map_err(|e| format!("profiles: {e}"))?,
        )
    } else {
        (Vec::new(), profile_ops::TenantAccess::default())
    };
    let mut tenant = tenant;
    tenant.touches = tenant_touches::DoorTouches::read(pool)
        .await
        .map_err(|e| format!("tenant touches: {e}"))?;
    engine_from_directory(
        f,
        &rows,
        &tenant,
        &presence::current(),
        &pause::current(),
        &delegable::current(),
        &access_template::current(),
    )
}

/// The access engine, from `members` rows (`$space`, `id`, `role`, `status`,
/// `principal`) wherever
/// they were read: one database in [`deployment_engine`], or each space's own
/// database in [`directory::routed_engine`].
pub fn engine_from_members(
    f: &Fixture,
    rows: &[Vec<Option<String>>],
) -> Result<ordo_identity::AccessEngine, String> {
    engine_from_members_under(f, rows, &presence::current())
}

/// [`engine_from_members`] under an explicit presence policy: which platform
/// ops require a fresh passkey assertion. The one the deployment installed
/// is what [`engine_from_members`] uses, so every rebuild of the door
/// (a deploy, a member change, the refresh timer) agrees.
pub fn engine_from_members_under(
    f: &Fixture,
    rows: &[Vec<Option<String>>],
    policy: &presence::PresencePolicy,
) -> Result<ordo_identity::AccessEngine, String> {
    engine_from_members_with(f, rows, policy, &pause::current())
}

/// [`engine_from_members_under`] with an explicit pause policy as well: which
/// tenant roles hold `std.space.pause` and `std.space.resume` (27ar). The
/// installed one is what every rebuild of the door uses.
pub fn engine_from_members_with(
    f: &Fixture,
    rows: &[Vec<Option<String>>],
    policy: &presence::PresencePolicy,
    pausing: &pause::PausePolicy,
) -> Result<ordo_identity::AccessEngine, String> {
    engine_from_members_delegating(f, rows, policy, pausing, &delegable::current())
}

/// [`engine_from_members_with`] with an explicit delegable-ops policy as
/// well: which delete ops the app developer opened to delegated tokens
/// (SH-20, checklist 11-4d). The installed one is what every rebuild of the
/// door uses.
pub fn engine_from_members_delegating(
    f: &Fixture,
    rows: &[Vec<Option<String>>],
    policy: &presence::PresencePolicy,
    pausing: &pause::PausePolicy,
    delegating: &delegable::DelegablePolicy,
) -> Result<ordo_identity::AccessEngine, String> {
    engine_from_directory(
        f,
        rows,
        &profile_ops::TenantAccess::default(),
        policy,
        pausing,
        delegating,
        &access_template::current(),
    )
}

/// The whole door, from everything it reads: the `members` rows, what each
/// tenant changed about its profile and who is in its groups (`tenant`),
/// the deployment's policies, and the app developer's profile `template`.
///
/// Each tenant's profile is the deployment's profile with that tenant's own
/// lines laid over it ([`profile_ops::tenant_profile`]), so a tenant's change
/// reaches that tenant alone.
pub fn engine_from_directory(
    f: &Fixture,
    rows: &[Vec<Option<String>>],
    tenant: &profile_ops::TenantAccess,
    policy: &presence::PresencePolicy,
    pausing: &pause::PausePolicy,
    delegating: &delegable::DelegablePolicy,
    template: &access_template::AccessTemplate,
) -> Result<ordo_identity::AccessEngine, String> {
    engine_from_directory_served(
        f,
        &Served::default(),
        rows,
        tenant,
        policy,
        pausing,
        delegating,
        template,
    )
}

/// Build the access engine from every space's own database, reading every
/// one of them. The boot's build, and what a caller without a
/// [`directory::Cache`] gets.
pub async fn routed_engine(
    f: &Fixture,
    control: &ordo_exec::Pool,
    credentials: &dyn ordo_exec::route::DbCredentials,
    template: &ordo_exec::PoolConfig,
) -> Result<directory::Directory, ordo_fault::StoreFault> {
    let reads = directory::prefetch(control, credentials, template, directory::Scope::All).await;
    build_directory(
        &mut directory::Cache::default(),
        reads,
        f,
        control,
        credentials,
        template,
    )
    .await
}

/// Take in `reads`, read the control database through `cache`, and build
/// the engine.
pub async fn build_directory(
    cache: &mut directory::Cache,
    reads: directory::Reads,
    f: &Fixture,
    control: &ordo_exec::Pool,
    credentials: &dyn ordo_exec::route::DbCredentials,
    template: &ordo_exec::PoolConfig,
) -> Result<directory::Directory, ordo_fault::StoreFault> {
    build_directory_served(
        cache,
        reads,
        f,
        &Served::default(),
        control,
        credentials,
        template,
    )
    .await
}

/// [`build_directory`] for a node serving `served.others` beside `f`: the
/// engine grants every served version's ops
/// ([`engine_from_directory_served`]).
pub async fn build_directory_served(
    cache: &mut directory::Cache,
    reads: directory::Reads,
    f: &Fixture,
    served: &Served,
    control: &ordo_exec::Pool,
    credentials: &dyn ordo_exec::route::DbCredentials,
    template: &ordo_exec::PoolConfig,
) -> Result<directory::Directory, ordo_fault::StoreFault> {
    let read = cache.read(reads, control, credentials, template).await?;
    let engine = engine_from_directory_served(
        f,
        served,
        &read.rows,
        &read.tenant,
        &presence::current(),
        &pause::current(),
        &delegable::current(),
        &access_template::current(),
    )?;
    Ok(directory::Directory {
        engine,
        unread: read.unread,
        unread_spaces: read.unread_spaces,
        kept_stale: read.kept_stale,
        dialled: read.dialled,
        databases: read.databases,
    })
}

/// The program versions a node serves beside the active one, by name
/// (`plan-versions.md` §1.4, §1.7).
#[derive(Default, Clone)]
pub struct Served {
    /// The active version's name. `None` for an engine that knows no
    /// versions: it then holds no per-version manifests.
    pub active: Option<String>,
    /// Every other served version, by name.
    pub others: Vec<(String, Arc<Fixture>)>,
}

/// [`engine_from_directory`] for a node serving `served.others` beside `f`,
/// the active version (`plan-versions.md` §1.4, increment 3).
///
/// The profile grants every op and function any served version declares,
/// by name, so a tenant pinned to another version may call its own ops.
/// An op both declare is granted and pinned as `f` declares it. The door
/// looks an op up in the caller's tenant's version
/// (`OpRegistry::get_in`), so an op only another version declares is
/// unregistered to the active version's tenants all the same.
///
/// When the versions are named, the engine also holds each version's ops
/// as that version declares them (§1.7), so a share or grant made in a
/// tenant pins its own version's manifests and is judged by them.
#[allow(clippy::too_many_arguments)]
pub fn engine_from_directory_served(
    f: &Fixture,
    served: &Served,
    rows: &[Vec<Option<String>>],
    tenant: &profile_ops::TenantAccess,
    policy: &presence::PresencePolicy,
    pausing: &pause::PausePolicy,
    delegating: &delegable::DelegablePolicy,
    template: &access_template::AccessTemplate,
) -> Result<ordo_identity::AccessEngine, String> {
    use ordo_identity::principal::{AccessProfile, SpaceId};

    let mut engine = ordo_identity::AccessEngine::new();
    // A provider's two-step claim counts where the app developer and the
    // tenants said so (`plan-auth-federated.md` §8.2). Nothing installed is
    // nowhere.
    if let Some(acceptance) = presence::upstream() {
        engine.accept_upstream(acceptance);
    }
    let mut profile = AccessProfile::new();
    let spaces = member_spaces(&mut engine, rows);

    let specs = served_specs(f, served, &mut engine);
    profile = grant_program_ops(&mut engine, profile, &specs, template);

    profile = grant_functions(f, served, template, profile);

    profile = grant_blob_read(&mut engine, profile);

    profile = grant_deployment_surfaces(&mut engine, profile);

    profile = grant_platform_ops(&mut engine, profile, tenant, policy, pausing, template);
    // A profile per space the directory named. A
    // space with no `members` row gets none, and is right to: there is
    // nobody in it for a profile to grant anything to, and installing one
    // anyway would make a space that does not exist indistinguishable from
    // one that does to everything downstream of the engine.
    //
    // Each space gets the deployment's profile with its own lines laid over
    // it, and its own group links: what one tenant changed is read from that
    // tenant's rows and installed in that tenant alone.
    profile_ops::install_groups(&mut engine, tenant);
    let program: std::collections::BTreeSet<String> =
        specs.iter().map(|(s, _)| s.name.clone()).collect();
    for space in &spaces {
        let own = profile_ops::tenant_profile(&engine, &profile, space, tenant, &program);
        engine.set_profile(&SpaceId(space.clone()), own);
    }
    // What a delegated token may never call: every delete the app developer
    // did not open, and every platform write (`delegable`'s module doc).
    let specs: Vec<OpSpec> = specs.into_iter().map(|(s, _)| s).collect();
    delegable::close(&mut engine, &specs, &platform_ops::specs(), delegating);
    // Platform ops and functions mean the same in every version.
    engine.share_unversioned(&program);
    Ok(engine)
}

/// Every member row, installed in the engine: who is in which space, at
/// which role, and whether suspended. Answers the spaces the rows named.
fn member_spaces(
    engine: &mut ordo_identity::AccessEngine,
    rows: &[Vec<Option<String>>],
) -> std::collections::BTreeSet<String> {
    use ordo_identity::principal::{PrincipalId, Role, SpaceId};

    let mut spaces: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for r in rows {
        let (Some(space), Some(id), role) = (r[0].clone(), r[1].clone(), r[2].clone()) else {
            continue;
        };
        // A group is a set of people, not a member who signs in.
        if r.get(5).and_then(|k| k.as_deref()) == Some("group") {
            continue;
        }
        let role = match role.as_deref() {
            Some("owner") => Some(Role::Owner),
            Some("manager") => Some(Role::Manager),
            Some("editor") => Some(Role::Editor),
            Some("viewer") => Some(Role::Viewer),
            // No role is a **guest**: a seat that reaches only what a share
            // grant lists (`plan-sharing.md` §3.1). It used to read as a
            // viewer, which let a seat minted for one shared row call every
            // read op the viewer profile lists. An unrecognised word is
            // treated the same way, the narrower reading: a role this build
            // has never heard of must not widen into a viewer.
            _ => None,
        };
        // **The person, not the row.** A member is keyed by the principal the
        // `principal` column names, and carries its own row id, which is what
        // `$caller` binds to (E1). A row with no principal, or a caller
        // handing over the old four-column shape, is keyed by its id: that
        // is the member id standing in as the subject, which is what tests
        // and `ordo dev` mint their tokens with.
        // A seat that has **left** is no membership at all (27aq), and nor is
        // one whose person then deleted their account (`deleted`). Its row
        // stays so the rows that point at it keep a target, and the door
        // gives it nothing: not a suspension a reinstate could undo.
        if r.get(3)
            .and_then(|s| s.as_deref())
            .is_some_and(crate::release_ops::is_gone)
        {
            continue;
        }
        // **A member of a staging clone is no membership anyone signs in
        // as** (`plan-versions.md` §3.4, Q12). Its sign-in link was never
        // carried; the row stays so the clone's rows keep their authors,
        // and a staging admin opens the clone through `clones::CloneAccess`.
        if r.get(4)
            .and_then(|p| p.as_deref())
            .is_some_and(|p| p.starts_with(clones::CLONE_PRINCIPAL_PREFIX))
        {
            spaces.insert(space);
            continue;
        }
        let principal = PrincipalId(
            r.get(4)
                .and_then(|p| p.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| id.clone()),
        );
        engine.set_member(&SpaceId(space.clone()), &principal, &id, role);
        // Suspended, and only on the exact word. Anything else, including a
        // status this build has never heard of, leaves the member active:
        // the column is the platform's own and a value outside its two is a
        // defect to surface elsewhere, where refusing a whole space's
        // members over it would be an outage caused by a typo. `get(3)`
        // rather than `[3]` so a caller handing over the old three-column
        // rows degrades to the old behaviour instead of panicking the door.
        if r.get(3).and_then(|s| s.as_deref()) == Some("suspended") {
            engine.suspend(&SpaceId(space.clone()), &principal);
        }
        spaces.insert(space);
    }
    spaces
}

/// Each op once, from the first served version that declares it, and each
/// served version's ops deployed as it declares them.
fn served_specs<'f>(
    f: &'f Fixture,
    served: &'f Served,
    engine: &mut ordo_identity::AccessEngine,
) -> Vec<(OpSpec, &'f Fixture)> {
    // Profile: reads for every role, writes for editor and up. Deliberately
    // explicit per role — `Role::level` is a level, not a hierarchy, so
    // there is no inheritance to lean on.
    // Each op once, from the first served version that declares it: the
    // active one first.
    let mut specs: Vec<(OpSpec, &Fixture)> = build_specs(f).into_iter().map(|s| (s, f)).collect();
    for (_, o) in &served.others {
        for s in build_specs(o) {
            if !specs.iter().any(|(have, _)| have.name == s.name) {
                specs.push((s, o.as_ref()));
            }
        }
    }
    // Each served version's ops as it declares them (§1.7): what a share or
    // grant made in a tenant on that version pins, and is judged by.
    if let Some(active) = &served.active {
        let named =
            std::iter::once((active, f)).chain(served.others.iter().map(|(v, o)| (v, o.as_ref())));
        let mut schemas = Vec::new();
        for (version, fx) in named {
            for s in build_specs(fx) {
                if let Some(pin) = op_pin(fx, &s.name) {
                    engine.deploy_op_in(version, &s.name, pin);
                }
                if s.kind == OpKind::Read {
                    engine.note_read(Some(version), &s.name);
                }
            }
            schemas.push((version.clone(), &fx.schema));
        }
        // A token made before a rename is read in the names its tenant's
        // version uses, as a stored grant is rewritten
        // (`crate::grant_names`).
        engine.set_restate(crate::grant_names::restater(&schemas));
    }
    specs
}

/// The program's ops: each one's default roles and its pin.
fn grant_program_ops(
    engine: &mut ordo_identity::AccessEngine,
    mut profile: ordo_identity::principal::AccessProfile,
    specs: &[(OpSpec, &Fixture)],
    template: &access_template::AccessTemplate,
) -> ordo_identity::principal::AccessProfile {
    for (s, declared_by) in specs {
        let writes = !matches!(s.kind, OpKind::Read);
        // std ops are **registry-present, exposure opt-in**
        // (`std-library.md` §5 rules 2 and 3): deriving an op and exposing
        // it are different acts. This template is the fixture's profile,
        // so rule 3 is what it must implement — std reaches owner and
        // manager, and viewer/editor access to a whole derived row is a
        // per-space loosening a manager performs deliberately.
        //
        // Without this the blanket grant below would hand every viewer the
        // entire std surface of every entity the moment std derived — one
        // deploy turning a fixture convenience into the largest privilege
        // escalation in the system. The rule is cheap to state and the
        // failure it prevents is not recoverable by noticing later.
        // The app developer's default for this op, when the template names
        // it, in place of the built-in one (`access_template`).
        for role in access_template::default_roles(template, &s.name, writes) {
            profile = profile.allow(role, &s.name);
        }
        // Deploy-time: the op's manifest hash, from the same manifest the
        // catalog publishes.
        if let Some(pin) = op_pin(declared_by, &s.name) {
            engine.deploy_op(&s.name, pin);
        }
        if !writes {
            engine.note_read(None, &s.name);
        }
    }
    profile
}

/// Backend functions, `by member` or as the template names them.
fn grant_functions(
    f: &Fixture,
    served: &Served,
    template: &access_template::AccessTemplate,
    mut profile: ordo_identity::principal::AccessProfile,
) -> ordo_identity::principal::AccessProfile {
    use ordo_identity::principal::Role;

    // **Backend functions**, `by member`: every role in the tenant may call
    // one, and a guest, who holds no role, may not
    // (`plan-backend-functions.md` §7). The template may name a function as
    // it names an op. Nothing granted them before 2026-10-31, so the
    // serving binary answered `access_denied` to every call; the door tests
    // ran a checker of their own. `tests/upgrade_continuity.rs` calls them
    // through the binary.
    let mut funcs: Vec<&String> = Vec::new();
    for fx in std::iter::once(f).chain(served.others.iter().map(|(_, o)| o.as_ref())) {
        // A triggered function has no door, so no role is granted it.
        for func in fx.schema.functions.iter().filter(|f| f.trigger.is_none()) {
            if !funcs.contains(&&func.name.name) {
                funcs.push(&func.name.name);
            }
        }
    }
    for name in funcs {
        let roles = match template.roles_for(name) {
            Some(roles) => roles.to_vec(),
            None => vec![Role::Viewer, Role::Editor, Role::Manager, Role::Owner],
        };
        for role in roles {
            profile = profile.allow(role, name);
        }
    }
    profile
}

/// The blob door's read gate, for manager and owner.
fn grant_blob_read(
    engine: &mut ordo_identity::AccessEngine,
    mut profile: ordo_identity::principal::AccessProfile,
) -> ordo_identity::principal::AccessProfile {
    use ordo_identity::principal::Role;

    // The deployment's own surfaces. Not registered ops — reserved names in
    // the same namespace, so who may see the deployment's internals is
    // decided by the access model that already exists rather than by a
    // second, parallel notion of "operator" with its own credential.
    //
    // Owner only, and for a stated reason each: `/health/deep` names the
    // KeyProvider and the database, `/metrics` carries principal ids
    // and op names across every space this process served, and
    // `/security/alerts` names which principals this process's judgement
    // says look like they are probing. A manager who may edit data has no
    // business reading any of them.
    // **The blob door's read gate**, and it is here because it was
    // nowhere: `GET /blob/{ref}` checks `std.$blob.get`, nothing granted
    // it, and so every blob read answered `access_denied` for every
    // principal — with the row guard inside `PlatformBlobs::read`
    // unreachable behind it. Found by the first test to drive that route
    // through a real deployment.
    //
    // **Manager and owner**, which is the std exposure rule above applied
    // rather than excepted. Reading a file is reading part of a row, and
    // rule 3 says viewer/editor access to a derived row is a per-space
    // loosening a manager performs deliberately; a blob read that reached
    // viewers by default would be a way around that rule for exactly the
    // rows most worth protecting.
    //
    // The residual is worth stating rather than discovering. A viewer who
    // can read a row through an **authored** op still cannot read its
    // file, because authored ops are granted individually and this gate is
    // not one of them. That fails closed, which is the right direction to
    // be wrong in, and it is the same loosening `std.E.get` already needs
    // — but an app whose viewers must see avatars has to perform it, and
    // that is a fact its author should meet here rather than in support.
    //
    // There is no write counterpart: `PUT /blob/{entity}/{field}/{id}`
    // names its entity in the URL, so it checks that entity's own
    // `std.E.update` and inherits the rule with nothing to grant.
    for op in [ordo_api::blob::BLOB_READ_OP] {
        for role in [Role::Manager, Role::Owner] {
            profile = profile.allow(role, op);
        }
        engine.deploy_op(
            op,
            ordo_identity::OpPin {
                manifest_hash: ordo_identity::principal::ManifestHash::of(op.as_bytes()),
                version: None,
                contract: false,
                unguarded: false,
                entities: Vec::new(),
            },
        );
    }
    profile
}

/// The deployment's own surfaces, for the owner.
fn grant_deployment_surfaces(
    engine: &mut ordo_identity::AccessEngine,
    mut profile: ordo_identity::principal::AccessProfile,
) -> ordo_identity::principal::AccessProfile {
    use ordo_identity::principal::Role;

    // **`SECEVENTS_OP` is in this list and is not like the others.**
    //
    // The profile this function builds is deployment-wide policy installed
    // in **every** space, so `Role::Owner` here means "the owner of whatever
    // space the request is bound to". For the others that is the
    // deployment's own space, because `serve::authorize` binds it. For
    // `/security/events` it is the space the caller named, which is the
    // whole point of 7d(b): a tenant owner holds this op **in their own
    // space** and holds nothing in anybody else's, because they have no
    // members row there. So the ordinary access model answers "may this
    // person read this space's denials" with no second notion of operator.
    //
    // One consequence, stated because it is a policy choice and not a
    // leftover: a **deployment** operator does not thereby gain read of
    // every tenant's stream. That follows §6.1's split — the deployment's
    // own stream is the operator's artifact and a space's is its members' —
    // and an operator who needs a tenant's record reads it with `ordo
    // verify --space` at the database, which is an act on the host rather
    // than a route anyone can call.
    //
    // Owner-only rather than manager-and-owner, matching `/security/alerts`
    // and 7d's own done-when. The contrary argument is real and is the one
    // `callersOf` below makes — an audit surface its own administrator
    // cannot read pushes deployments to hand out owner — so this is the
    // conservative direction on a disclosure that names suspects, and is
    // worth revisiting rather than assumed settled.
    //
    // `USAGE_OP` joins them on `ALERTS_OP`'s argument (console step 7):
    // `serve::usage_route` authorizes against it in the deployment's own
    // space, and nothing deployed it, so `/usage` refused every caller of a
    // deployment built through this function, its owner included.
    for op in [
        access_template::HEALTH_DEEP_OP,
        access_template::METRICS_OP,
        access_template::ALERTS_OP,
        access_template::SECEVENTS_OP,
        access_template::USAGE_OP,
    ] {
        profile = profile.allow(Role::Owner, op);
        // Deployed with a pin like every other op, so a capability grant
        // naming one dies if what it discloses changes.
        //
        // These are the deployment's own surfaces, not compiled ops: they
        // touch no entity, so the pin has an empty entity list and its hash
        // is over the op name. An empty shape is honest here — there is no
        // row bound to state, because there are no rows.
        //
        // `ALERTS_OP` joins the other two on the same argument rather than
        // on a new one: `serve::alerts_route` already authorizes against it
        // and nothing deployed it, so the route denied everyone in every
        // deployment built through this function (a mounted route with no
        // op behind it), found by D0's own test rather than by an operator
        // reaching for it during an incident.
        engine.deploy_op(
            op,
            ordo_identity::OpPin {
                manifest_hash: ordo_identity::principal::ManifestHash::of(op.as_bytes()),
                version: None,
                contract: false,
                unguarded: false,
                entities: Vec::new(),
            },
        );
    }
    profile
}

/// The platform ops: their roles, presence, delegation and pins.
fn grant_platform_ops(
    engine: &mut ordo_identity::AccessEngine,
    mut profile: ordo_identity::principal::AccessProfile,
    tenant: &profile_ops::TenantAccess,
    policy: &presence::PresencePolicy,
    pausing: &pause::PausePolicy,
    template: &access_template::AccessTemplate,
) -> ordo_identity::principal::AccessProfile {
    use ordo_identity::principal::Role;

    // 8r: the platform ops. Two rules, and both are argued in
    // `platform_ops`'s module doc.
    //
    // **Manager and owner, explicitly listed.** Roles carry no implicit
    // hierarchy, so "and above" has to be spelled. Not editor: an editor
    // cannot change who may call anything, so the answer informs no act
    // available to them and what they would gain is a map of the space's
    // privilege structure. Not owner-only: the manager is the role that
    // administers the answer, and an audit surface its own administrator
    // cannot read is one that pushes deployments to hand out owner.
    //
    // **Step-up.** `callersOf` returns every member who can call an op,
    // every group and override behind them, and every capability grant over
    // it — whose it is and which client it was consented to. That last part
    // is other people's consent records, and `require_step_up`'s own doc
    // names full export as what belongs here. §5 pins that capability
    // tokens can never satisfy step-up, so this is also the mechanism that
    // makes the op structurally human-only: Alice may delegate Alice's
    // authority, and Bob's connected apps are not hers to delegate. Reusing
    // step-up rather than minting a "human-only" flag matters — the
    // platform has exactly one mechanism for *not delegable*, and a second
    // would be a second thing to get right.
    for spec in platform_ops::specs() {
        // **A person's own answer is for every role and asks for no
        // presence.** `std.person.tenants` tells the caller which tenants
        // they belong to and nothing else, so it is no administration and
        // belongs to viewers too. It is handled here and skips the role
        // list and the step-up below, which are for ops that act on a space.
        if platform_ops::person_scoped(&spec.name) {
            profile = grant_person_scoped(engine, profile, &spec);
            continue;
        }
        // **The exit ops are the owner's alone.** `platform_ops::owner_only`
        // owns that decision so it sits beside the ops rather than in this
        // loop, where a role list gets loosened by whoever is next editing
        // the engine. Ending a space and disclosing all of it are not
        // administration: a manager administers who may do what, and these
        // two are the acts that end the thing being administered.
        //
        // Blanket-listing every platform op for `Manager` — which is what
        // this loop did while `callersOf` was the only one — would have made
        // `std.space.delete` manager-reachable the moment it was added, in
        // silence.
        // **Leaving is every member's own act** (27aq): any role may ask, and
        // the program's release rule decides. A guest has no role here and
        // keeps `/auth/share/leave`.
        // **Pausing from inside a tenant is the app developer's grant**
        // (27ar, owner 2026-10-05): the roles the pause policy names, and
        // by default none, which leaves the op to the deployment owner.
        let governed = crate::session_policy::TEMPLATE_GOVERNED.contains(&spec.name.as_str());
        // The tenant setter, when the template names it: its roles, and the
        // owner as well, so a closed setter is refused by the op with the
        // setting that opens it rather than by the door's one denial
        // (`session_policy::closed_by_template`).
        let with_owner: Option<Vec<Role>> = template
            .roles_for(&spec.name)
            .filter(|_| crate::session_policy::TENANT_SETTERS.contains(&spec.name.as_str()))
            .map(|r| {
                let mut v = r.to_vec();
                if !v.contains(&Role::Owner) {
                    v.push(Role::Owner);
                }
                v
            });
        // Moving a tenant off a revoked version from inside it is the app
        // developer's grant too (ruled 2026-11-05), none by default.
        let moving = crate::revoked_moves::current();
        let roles: &[Role] = if let Some(granted) = pausing.roles_for(&spec.name) {
            granted
        } else if let Some(granted) = moving.roles_for(&spec.name) {
            granted
        } else if let Some(granted) = with_owner.as_deref() {
            granted
        } else if let Some(granted) = template.roles_for(&spec.name).filter(|_| governed) {
            // The app developer's template, for the two session policy ops
            // it may name (`access_template`).
            granted
        } else {
            platform_ops::default_roles(&spec.name)
        };
        for role in roles {
            profile = profile.allow(*role, &spec.name);
        }
        guard_platform_op(engine, &spec, tenant, policy);
    }
    profile
}

/// A person's own platform op: every role, no presence.
fn grant_person_scoped(
    engine: &mut ordo_identity::AccessEngine,
    mut profile: ordo_identity::principal::AccessProfile,
    spec: &OpSpec,
) -> ordo_identity::principal::AccessProfile {
    use ordo_identity::principal::Role;

    for role in [Role::Viewer, Role::Editor, Role::Manager, Role::Owner] {
        profile = profile.allow(role, &spec.name);
    }
    // In the deployment's own space, any signed-in person, seat or none
    // (owner, 2026-12-08, ask 37). The door names the own space
    // (`IdentityAccess::wire_console_home`); every other space keeps the
    // role list above.
    engine.open_to_any_person(&spec.name);
    // The list is the person's own memberships, so a capability grant or a
    // delegated token (an agent acting for a person) never reaches it, in
    // any space and for a member too (owner, 2026-12-08, ask 39). The same
    // refusal `GET /auth/spaces` gives (`OpNotDelegable`). A peer call on
    // behalf of a person carries neither, so it is unaffected.
    engine.forbid_delegation(&spec.name);
    engine.forbid_capability(&spec.name);
    engine.deploy_op(
        &spec.name,
        ordo_identity::OpPin {
            manifest_hash: ordo_identity::principal::ManifestHash::of(
                platform_ops::manifest(spec).to_string().as_bytes(),
            ),
            unguarded: false,
            entities: Vec::new(),
            version: None,
            contract: false,
        },
    );
    profile
}

/// A platform op's presence, tenant touch, delegation and capability rules,
/// and its pin.
fn guard_platform_op(
    engine: &mut ordo_identity::AccessEngine,
    spec: &OpSpec,
    tenant: &profile_ops::TenantAccess,
    policy: &presence::PresencePolicy,
) {
    // Presence, unless the app developer said this op does not need it
    // (`ORDO_STEP_UP_EXEMPT_OPS`, owner 2026-09-29). The default is that
    // every platform op does, so an op nobody named still asks.
    // The consent ceremony asks for presence at the approval alone:
    // reading a request, declining it, listing and revoking take
    // nothing from anyone but the agent (11-4b).
    let consent_free =
        crate::consent::any_member(&spec.name) && !crate::consent::asks_presence(&spec.name);
    if policy.requires(&spec.name, spec.kind) && !consent_free {
        engine.require_step_up(&spec.name);
    }
    // A tenant's own touch, where the app developer exposed it (owner,
    // 2026-11-05): after the per-op settings, before the level.
    if !consent_free {
        tenant_touches::install(engine, &spec.name, spec.kind, policy, &tenant.touches);
    }
    // **Signed in means authenticated** (owner, 2026-10-22): a read asks
    // for no touch unless the deployment is strict
    // (`ORDO_PRESENCE_ON_READS`). The touch was also what kept a
    // capability token off a platform read such as `callersOf`, so a read
    // the app developer did not name in `ORDO_STEP_UP_EXEMPT_OPS` stays
    // undelegable by saying so directly.
    if spec.kind == OpKind::Read && !policy.exempts(&spec.name) {
        engine.forbid_delegation(&spec.name);
    }
    // **A level that frees a change of its touch frees it for a person
    // only** (`ORDO_SECURITY_LEVEL`, owner 2026-11-05). The touch is what
    // kept a capability grant off a platform change, so a change the app
    // developer did not name in `ORDO_STEP_UP_EXEMPT_OPS` stays closed to
    // grants by saying so directly.
    if spec.kind != OpKind::Read && !policy.exempts(&spec.name) {
        engine.forbid_capability(&spec.name);
    }
    // Deployed with a pin like every other op. A platform op's manifest
    // is the hand-written spec, so the hash is over that document; it
    // touches no compiled entity, so the entity list is empty — the same
    // honest empty shape the deployment's own surfaces pin above.
    engine.deploy_op(
        &spec.name,
        ordo_identity::OpPin {
            manifest_hash: ordo_identity::principal::ManifestHash::of(
                platform_ops::manifest(spec).to_string().as_bytes(),
            ),
            unguarded: false,
            entities: Vec::new(),
            version: None,
            contract: false,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_level::SecurityLevel;
    use ordo_identity::principal::{AccessProfile, Role};

    const ROLES: [Role; 4] = [Role::Viewer, Role::Editor, Role::Manager, Role::Owner];

    /// The platform ops as a door built under `policy` grants them, with
    /// nothing else set: no template, no tenant role that pauses or moves.
    fn door(policy: &presence::PresencePolicy) -> (ordo_identity::AccessEngine, AccessProfile) {
        let mut engine = ordo_identity::AccessEngine::new();
        let profile = grant_platform_ops(
            &mut engine,
            AccessProfile::new(),
            &profile_ops::TenantAccess::default(),
            policy,
            &pause::PausePolicy::deployment_only(),
            &access_template::AccessTemplate::none(),
        );
        let delegable = delegable::DelegablePolicy::closed();
        delegable::close(&mut engine, &[], &platform_ops::specs(), &delegable);
        (engine, profile)
    }

    fn words(roles: impl IntoIterator<Item = Role>) -> String {
        let words: Vec<&str> = roles.into_iter().map(Role::as_str).collect();
        match words.is_empty() {
            true => "nobody".into(),
            false => words.join("+"),
        }
    }

    /// Every platform op's gates, one line each, in the served order: the
    /// default roles and the roles the door grants, the situation a write
    /// falls in, the levels at which the door asks for a touch (`strict` is
    /// `ORDO_PRESENCE_ON_READS=on` at high), whether an agent may be lent it,
    /// and whether it answers on a paused tenant.
    ///
    /// A changed line is an op somebody may now call, or may no longer: copy
    /// the printed list into the fixture only when that is the ruling.
    #[test]
    fn every_platform_ops_gates_match_the_snapshot() {
        let doors = [
            ("low", SecurityLevel::Low),
            ("standard", SecurityLevel::Standard),
            ("high", SecurityLevel::High),
        ]
        .map(|(word, level)| {
            let policy = presence::PresencePolicy::standard().with_level(level);
            (word, door(&policy).0)
        });
        let strict = door(&presence::PresencePolicy::everything_required()).0;
        let (engine, profile) = door(&presence::PresencePolicy::standard());
        let asks = |e: &ordo_identity::AccessEngine, op: &str| {
            e.step_up_for(op, None) != ordo_identity::StepUpRequirement::None
        };
        let got: String = platform_ops::specs()
            .iter()
            .map(|s| {
                let op = s.name.as_str();
                let mut touch: Vec<&str> = doors
                    .iter()
                    .filter(|(_, e)| asks(e, op))
                    .map(|(word, _)| *word)
                    .collect();
                if asks(&strict, op) {
                    touch.push("strict");
                }
                let situation = match (s.kind, crate::security_level::situation_of(op)) {
                    (OpKind::Read, _) => "read",
                    (_, Some(s)) => s.word(),
                    (_, None) => "unplaced",
                };
                format!(
                    "{op} default={} door={} {situation} touch={} lent={} paused={}\n",
                    words(platform_ops::default_roles(op).iter().copied()),
                    words(ROLES.into_iter().filter(|r| profile.allows(*r, op))),
                    if touch.is_empty() {
                        "never".into()
                    } else {
                        touch.join("+")
                    },
                    engine.delegable(op),
                    pause::answers_while_paused(op),
                )
            })
            .collect();
        assert!(
            got == include_str!("platform_ops/gates.snapshot"),
            "the platform ops' gates changed; they are now:\n{got}"
        );
    }
}
