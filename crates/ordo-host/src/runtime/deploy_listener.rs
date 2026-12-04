//! The deploy listener: hear deploy notifications and swap what they name.

use std::sync::Arc;

use crate::deploy::{self, Swapped};

use super::access::{refresh_access, refresh_access_for};
use super::assemble::Runtime;
use super::blob::blob_needed;
use super::credentials::report_deployment_owners;
use super::now_secs;

/// Listen for deploy notifications and swap what they name.
///
/// Returns `None` when the channel cannot be opened, which is logged and is
/// not fatal: a node that cannot hear about deploys still serves the
/// version it has.
pub(super) async fn spawn_deploy_listener(
    rt: &Runtime,
    pin_every: std::time::Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let (listener, mut rx) = match deploy::listen_for_changes(&rt.pg).await {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!(
                "deploy channel: not listening ({e}) — deploys and new tenants need a restart"
            );
            return None;
        }
    };
    let pool = rt.pool.clone();
    let pg = rt.pg.clone();
    let keys = rt.keys.clone();
    let space = rt.space.clone();
    let deployment = rt.deployment.clone();
    let access = rt.access.clone();
    let metrics = rt.metrics.clone();
    let token_secret = rt.token_secret;
    let has_store = rt.blobs.is_some();
    let delegations = rt.delegations.clone();
    let credentials = rt.credentials.clone();
    let deployment_owners = rt.deployment_owners.clone();
    let pg_bus = rt.pg_bus.clone();
    let public = rt.api.public.clone();
    let catchup = rt.catchup.clone();
    let node_status = rt.node_status.clone();
    let routines = rt.routines.clone();
    let spaces = rt.spaces.clone();
    let functions = rt.functions.clone();
    let live_streams = rt.api.live_streams.clone();
    // The serving version's functions, read before the first call can come.
    {
        let current = deployment.current();
        match functions
            .reload(&pool, &current.version, &current.fixture.schema)
            .await
        {
            Ok(0) => {}
            Ok(n) => println!("functions: {n} loaded for version {}", current.version),
            Err(e) => eprintln!(
                "functions: none served for version {}: {e}",
                current.version
            ),
        }
    }
    // The boot's sweep: a tenant whose database was left behind while this
    // node was down is brought forward now rather than when it is asked for.
    catchup.nudge();

    // **Every tenant's pin, and every version they name** (`plan-versions.md`
    // §1.4, increment 3), before the first request: a tenant pinned beside
    // the active version is served its own from the start.
    // `versions.max_loaded`, `.memory_budget`, `.max_concurrent_loads` and
    // `.at_capacity` are stored in Ordo (owner, 2026-11-25) and read with
    // the pins; their former variables were adopted above.
    let pins = crate::pin_stream::PinStream::with_status(
        deployment.clone(),
        pool.clone(),
        pg.clone(),
        keys.clone(),
        space.clone(),
        node_status.clone(),
    );
    // `versions.new_tenant` is read from the control database with the
    // pins (`PinStream::settle`), and kept loaded so a new tenant is
    // provisioned with its tables.
    let rebuild = {
        let deployment = deployment.clone();
        let pool = pool.clone();
        let metrics = metrics.clone();
        let access = access.clone();
        let delegations = delegations.clone();
        let credentials = credentials.clone();
        let node_status = node_status.clone();
        let functions = functions.clone();
        let live_streams = live_streams.clone();
        let routines = routines.clone();
        move |read: crate::pin_stream::Read| {
            let deployment = deployment.clone();
            let pool = pool.clone();
            let metrics = metrics.clone();
            let access = access.clone();
            let delegations = delegations.clone();
            let credentials = credentials.clone();
            let node_status = node_status.clone();
            let functions = functions.clone();
            let live_streams = live_streams.clone();
            let routines = routines.clone();
            async move {
                for line in crate::pin_stream::log_lines(&read) {
                    println!("{line}");
                }
                // A tenant whose pin moved: every live feed this node holds
                // asks its door again now, and a feed opened under the
                // tenant's earlier version closes with `version_changed`.
                if !read.moved.is_empty() {
                    live_streams.recheck_now();
                }
                if let Some(named) = &read.new_tenant {
                    node_status.new_tenant(named.as_deref());
                }
                // Per-node health: a version a pin names that would not
                // load here, said on `/health/deploy` at once.
                if node_status.not_loaded(read.refused.clone()) && !read.versions_changed() {
                    node_status.write().await;
                }
                if !read.versions_changed() {
                    return;
                }
                // Each served version's functions, so a tenant pinned beside
                // the active version calls its own (§1.10).
                for line in functions.sync(&pool, &deployment).await {
                    println!("{line}");
                }
                // Schedules and listeners are the union over served
                // versions; each tenant runs what its own declares (§1.10).
                match routines.switch_served(&pool, &deployment).await {
                    Ok(line) => println!("{line}"),
                    Err(e) => eprintln!("versions: the routines were not switched ({e})"),
                }
                // The door knows every served version's ops.
                if let Err(e) = refresh_access(
                    &deployment,
                    &pool,
                    &token_secret,
                    &metrics,
                    &access,
                    delegations,
                    &credentials,
                )
                .await
                {
                    eprintln!("versions: the access engine did not rebuild ({e})");
                }
                node_status.also_serving(
                    deployment
                        .others()
                        .iter()
                        .map(|l| l.version.clone())
                        .collect(),
                );
                node_status.write().await;
            }
        }
    };
    match pins.reload().await {
        Ok(read) => rebuild(read).await,
        Err(e) => eprintln!(
            "pins: not read at boot ({e}); every tenant is served the active version until \
             the next read"
        ),
    }
    // **A signed-in request woke a version unloaded for idleness**
    // (`versions.idle_evict_after`): read the pins again, which loads it.
    // Wakes that arrive together are taken in one read.
    {
        let (tx, mut woken) = tokio::sync::mpsc::unbounded_channel::<String>();
        spaces.set_waker(Arc::new(move |version: String| {
            let _ = tx.send(version);
        }));
        let pins = pins.clone();
        let rebuild = rebuild.clone();
        tokio::spawn(async move {
            while let Some(version) = woken.recv().await {
                while woken.try_recv().is_ok() {}
                println!("versions: {version} woken by a request; loading it again");
                match pins.reload().await {
                    Ok(read) => rebuild(read).await,
                    Err(e) => eprintln!("pins: not read for a woken version ({e})"),
                }
            }
        });
    }
    // The reconcile tick: a whole read, whatever the stream said, the
    // version settings with it.
    {
        let pins = pins.clone();
        let rebuild = rebuild.clone();
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(pin_every);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            every.tick().await;
            loop {
                every.tick().await;
                match pins.reload().await {
                    Ok(read) => rebuild(read).await,
                    Err(e) => eprintln!("pins: not read on the reconcile tick ({e})"),
                }
                // Tenants on a revoked version move in their maintenance
                // window, and only then (ruled 2026-11-05).
                match crate::revoked_moves::sweep(&pool, now_secs()).await {
                    Ok(swept) => {
                        for line in crate::revoked_moves::log_lines(&swept) {
                            println!("{line}");
                        }
                    }
                    Err(e) => eprintln!("versions: the window moves were not read ({e})"),
                }
            }
        });
    }
    Some(tokio::spawn(async move {
        // Held for the task's life: dropping the listener closes the
        // channel.
        let _listener = listener;
        while let Some(note) = rx.recv().await {
            // A pin moved: read the stream from where this node left it.
            if note.channel == crate::versions::PINS_CHANNEL {
                match pins.tail().await {
                    Ok(read) => rebuild(read).await,
                    Err(e) => eprintln!(
                        "pins: the stream was not read ({e}); the reconcile tick reads them"
                    ),
                }
                continue;
            }
            // A new tenant, not a new version. The door is rebuilt and
            // nothing else is: no artifact is loaded, no version changes,
            // and `Deployment::swap` is not called, because the program
            // this node serves has not moved. See
            // `ordo_exec::jobs::MEMBERS_CHANNEL` for why this is its own
            // channel rather than a deploy with an empty payload.
            if note.channel == ordo_exec::jobs::MEMBERS_CHANNEL {
                let space = note.payload.trim();
                // A deletion on another replica is announced here too (PR
                // 59 finding): what this node holds of the space's keys is
                // read again, so an erased space has no custody here from
                // now on. A space that still has custody reads the same
                // keys back on its next use.
                keys.forget(&ordo_crypto::SpaceId(space.to_string()));
                // A pause or a resume on another replica is announced here
                // too (27ar). The register is reloaded whole from the
                // registry, so a resume lifts as surely as a pause holds.
                if let Err(e) = crate::pause::reload(&spaces, &pool).await {
                    eprintln!("space {space}: pause register not reloaded ({e}); the refresh tick tries again");
                }
                // Listen to the new tenant's database before the door
                // serves it, so no write to it is ever unheard. A failure
                // is a log line: the access refresh tick tries again.
                match pg_bus.refresh().await {
                    Ok(0) => {}
                    Ok(n) => println!("space {space}: now heard on {n} more database(s)"),
                    Err(e) => eprintln!("space {space}: live updates not attached yet ({e})"),
                }
                match refresh_access_for(
                    &deployment,
                    &pool,
                    &token_secret,
                    &metrics,
                    &access,
                    delegations.clone(),
                    &credentials,
                    space,
                )
                .await
                {
                    // Named at info level rather than kept quiet: an
                    // operator watching a tenant being created should see
                    // the moment it became reachable on this replica,
                    // because the alternative explanation for a 404 a
                    // second later is a bug.
                    Ok(()) => println!("space {space}: door rebuilt, now reachable on this node"),
                    // The tenant exists and this node cannot reach it.
                    // Not fatal and not retried here: a node that stops
                    // serving because one rebuild failed takes every
                    // existing tenant down over a tenant that has no rows
                    // yet. The next deploy rebuilds the door anyway, and a
                    // restart certainly does.
                    Err(e) => eprintln!(
                        "space {space}: created, and this node could not rebuild its door \
                         ({e}) — it is reachable on this node after the next deploy or restart"
                    ),
                }
                continue;
            }
            let version = note.payload.trim().to_string();
            let loaded =
                deploy::load_version(&pool, &pg, &version, keys.clone(), space.clone()).await;
            let verified = match loaded {
                Ok(v) => v,
                Err(e) => {
                    // The refusal is an operator alert, not an outage.
                    metrics.incr(crate::metrics::SHAPE_FAILURES, &[]);
                    eprintln!("deploy {version}: refused, still serving the old version — {e}");
                    continue;
                }
            };
            // The swap carries a freshly compiled fixture, so the custody
            // assertion runs again. A boot-time-only check would not catch
            // a regression that reached the tree after the first load.
            if !verified.custody_is(&keys) {
                eprintln!(
                    "deploy {version}: refused — the candidate does not seal through this \
                     deployment's KeyProvider"
                );
                continue;
            }
            // The same rule the boot took, on the same terms: a version
            // that declares a stored blob field is a version this node
            // cannot serve without a store. Refused rather than installed,
            // so the node keeps serving the old one — the deploy channel's
            // stated policy, and the alternative here is a door that
            // publishes a file field and 500s on the first upload.
            if !has_store {
                if let Some(field) = blob_needed(verified.schema()) {
                    eprintln!(
                        "deploy {version}: refused — `{field}` is a stored blob and \
                         ORDO_BLOB_STORE is not set on this node"
                    );
                    continue;
                }
            }
            // The activation moved every pin in its own transaction, so the
            // pins are read before the swap: from the swap on, no tenant is
            // served the old version from a pin this node had not yet read
            // as moved, and the catch-up the swap nudges sees the new pins.
            match pins.reload().await {
                Ok(read) => rebuild(read).await,
                Err(e) => eprintln!("pins: not read before the swap ({e})"),
            }
            // The bus learns the new version's ops and entities, and the
            // public cache drops everything: a deploy may move rows, and one
            // rule is easier to trust than a per-op diff
            // (`design-public-path.md` §3, ruled ask 11). Done inside the
            // swap, so no public read under the new version is answered
            // from the old version's cache (`versions-loaded-cache-flake`).
            let swapped = deployment.swap_then(verified, |next| {
                crate::public::after_deploy(&pg_bus, &public, &next.fixture)
            });
            match swapped {
                Swapped::AlreadyServing(v) => println!("deploy {v}: already serving"),
                Swapped::Refused(why) => {
                    metrics.incr(crate::metrics::SHAPE_FAILURES, &[]);
                    eprintln!("deploy {version}: refused, still serving the old version — {why}");
                }
                Swapped::Installed { from, to } => {
                    println!("deploy: {from} -> {to}");
                    // New calls run the new version's code; calls in flight
                    // finish on the entry they started with.
                    let schema = deployment.current().fixture.schema.clone();
                    if let Err(e) = functions.reload(&pool, &to, &schema).await {
                        eprintln!("deploy {to}: no functions served: {e}");
                    }
                    // The version swapped out keeps its table while a pin
                    // still names it.
                    for line in functions.sync(&pool, &deployment).await {
                        println!("{line}");
                    }
                    // Every tenant now on the new version: a live feed
                    // opened under the old one closes with
                    // `version_changed`.
                    live_streams.recheck_now();
                    // Every tenant's database that has not followed is
                    // closed as behind until it does. Asked for here, on
                    // every replica, because an apply made straight against
                    // the deployment's database reaches no tenant's.
                    catchup.nudge();
                    // 17v: the first `ordo apply` is what creates `members`,
                    // so it is also the moment the system space's founding
                    // row becomes writable on a deployment that booted
                    // against an empty database. Before the door rebuild
                    // below, which reads that table, so the row lands in the
                    // engine this swap installs rather than at the next
                    // restart. Idempotent on every later deploy, and a
                    // failure is a log line: a node that is serving must not
                    // stop serving over it.
                    match crate::provision::ensure_system_space(&pool, keys.as_ref()).await {
                        Ok(crate::provision::SystemSpace::Created) => {
                            println!(
                                "system space {}: founding row written",
                                crate::provision::SYSTEM_SPACE
                            )
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!(
                            "system space {}: not completed ({e}); it is minted but has no \
                             member row",
                            crate::provision::SYSTEM_SPACE
                        ),
                    }
                    // P0: the same first `apply` is when the deployment
                    // owners the environment names can be written, on a
                    // deployment that booted against an empty database.
                    match crate::provision::ensure_deployment_owners(
                        &pool,
                        keys.as_ref(),
                        &space.0,
                        &deployment_owners,
                        Some(access.recorder.as_ref()),
                        now_secs(),
                    )
                    .await
                    {
                        Ok(done) => report_deployment_owners(done, &space.0),
                        Err(e) => eprintln!("deployment owners: not completed ({e})"),
                    }
                    // A swap changes the ops, and the engine pins a
                    // manifest per op. Rebuilding is what keeps a
                    // capability grant tied to what it consented to.
                    match refresh_access(
                        &deployment,
                        &pool,
                        &token_secret,
                        &metrics,
                        &access,
                        delegations.clone(),
                        &credentials,
                    )
                    .await
                    {
                        Ok(()) => {}
                        Err(e) => eprintln!(
                            "deploy {to}: the access engine did not rebuild ({e}) — \
                             the door is still pinning the previous version's manifests"
                        ),
                    }
                    // The new version's routines, with no restart: added
                    // ones start, removed ones stop, retimed ones move.
                    // Before the row below, so an apply that waited sees
                    // them running.
                    match routines.switch_served(&pool, &deployment).await {
                        Ok(line) => println!("{line}"),
                        Err(e) => eprintln!(
                            "deploy {to}: the routines were not switched ({e}); the previous \
                             version's keep running until a restart"
                        ),
                    }
                    node_status.also_serving(
                        deployment
                            .others()
                            .iter()
                            .map(|l| l.version.clone())
                            .collect(),
                    );
                    // The door serves `to` from here: said in `$nodes`, which
                    // is what `ordo apply` waits on.
                    node_status.serving(&to).await;
                }
            }
        }
        eprintln!("deploy channel: closed — deploys now need a restart");
    }))
}
