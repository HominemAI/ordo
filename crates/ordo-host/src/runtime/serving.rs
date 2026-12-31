//! Serving: bind, serve, shut down, and the door router.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ordo_api::{ApiError, ErrorCode};

use super::assemble::Runtime;
use super::config::BootRefusal;
use super::deploy_listener::spawn_deploy_listener;
use super::now_secs;
use super::supervisor::start_supervisor;
use crate::deploy::Deployment;
use crate::platform_ops::names::acts_on_the_deployment;

// ── serving ──────────────────────────────────────────────────────────────

/// Say that this node is there, and only then read the keys again, before
/// anything here may seal.
///
/// Custody was opened early in the boot. A rotation and a destruction since
/// then were announced to nobody here, and `ordo keys destroy` waits only for
/// the nodes that have a row. With the row first there is no gap: a
/// destruction that looked before the row belongs to a rotation this read
/// sees, and one that looks after it waits for this node.
///
/// The row names no version yet, so an apply does not take this node for one
/// that serves. A read that fails is not fatal: the row says how old the keys
/// are, and the next refresh tries again.
///
/// Until the row is written, nothing here seals: that is the first line, and
/// nothing of a server runs before it. While the process was assembled there was
/// no such limit. What seals then is Ordo's own (the deployment's keys made at
/// the first boot), and it asks for its key in the transaction that stores it
/// ([`ordo_exec::keystore::key_stands`]): `ordo keys destroy` either counts the
/// value or has it refused, with no row here to wait for.
async fn announce_keys(rt: &Runtime) {
    rt.node_status.seal_only_with_a_row();
    rt.node_status.write().await;
    if let Err(e) = rt.keys.read_now() {
        eprintln!("keys: not read again before serving ({e}); the next refresh tries again");
    }
    // The row says for how long this node may seal, and it had not read the
    // keys when it was written.
    rt.node_status.write().await;
}

/// Bind, serve, and shut down in the order the tree's own data loss
/// requires.
///
/// ```text
/// 1  stop accepting            the listener closes
/// 2  drain in-flight HTTP      bounded by ORDO_SHUTDOWN_GRACE_SECS
/// 3  cancel the workers        R3
/// 4  flush the security drain  SecurityDrain::shutdown() -> Result<usize>
/// 5  release leadership        R3
/// 6  close the pool            drop; every socket closes
/// 7  exit 0 — or 1 if step 2 hit its bound
/// ```
pub async fn serve(mut rt: Runtime) -> Result<(), BootRefusal> {
    announce_keys(&rt).await;

    // 14 — the supervisor, BEFORE the door. A write that lands before
    // `drain_listener` has a cursor is a write whose events are read from
    // position 0 on the first drain: correct, but it makes the listener's
    // first pass walk the whole log. Registering cursors before traffic
    // keeps the first drain bounded.
    let supervisor = start_supervisor(&rt).await?;
    rt.platform = rt.platform.clone().with_supervisor(supervisor.clone());
    for (name, how) in supervisor.census() {
        println!("  worker      {name:<24} {how}");
    }
    for (name, why) in &supervisor.disabled {
        println!("  DISABLED    {name:<16} — {why}");
    }

    // P3: the census line for self-serve provisioning, read from the stored
    // setting rather than the environment because the stored one wins.
    if rt.platform.auth.is_some() {
        if let Some(line) = crate::self_serve::census_line(&rt.pool).await {
            println!("  provisioning {line}");
        }
    }

    // The address limits are proxy mode's. Set without it, each says what
    // turns it on, and the boot goes on.
    if rt.pacer.is_none() {
        for line in crate::proxy::inert_limits(|v| std::env::var_os(v).is_some()) {
            println!("  {line}");
        }
    }

    let app = door(&rt);

    // The signal handlers go in BEFORE the socket is bound. Tokio installs a
    // handler when the stream is created, and a SIGTERM that arrives while
    // none is installed takes the default action and kills the process
    // with no drain. Registering inside the shutdown future left exactly
    // that window between `bind` and the future's first poll, and an
    // orchestrator that probes the port and then stops the pod can land in
    // it (seen on CI, 2026-09-19).
    let shutdown = shutdown_signal();

    let listener = match tokio::net::TcpListener::bind(rt.cfg_addr).await {
        Ok(listener) => listener,
        Err(e) => {
            rt.node_status.leave().await;
            let why = format!("cannot bind {}: {e}", rt.cfg_addr);
            return Err(BootRefusal::Serve(why));
        }
    };

    // G16: what started this deployment, in its own security record and on
    // `/health/deep` (`crate::boot_record`). Written once the port is held,
    // so a start that never served is not recorded as a boot. Hashing the
    // binary reads the whole file, so it runs beside serving rather than in
    // front of it.
    {
        let recorder = rt.access.recorder.clone();
        let at = now_secs();
        tokio::spawn(async move {
            let booted = crate::boot_record::BootRecord::of_this_process(at).await;
            println!("  boot        {}", booted.detail());
            crate::boot_record::install(booted, &recorder);
        });
    }

    // `ordo ... --direct` uses since the last boot (`crate::direct_uses`):
    // each goes to the security stream as a `deploy` event, act
    // `direct-cli`, and the row is deleted.
    {
        let recorder = rt.access.recorder.clone();
        let pool = rt.pool.clone();
        tokio::spawn(async move {
            match crate::direct_uses::drain(&pool, &recorder).await {
                Ok(0) => {}
                Ok(n) => {
                    println!("  direct      {n} use(s) of `--direct` since the last boot, on the security log");
                    // Each row goes once its event is stored, not before
                    // (security audit 2026-11-05, L6). A row still here at
                    // the next boot is confirmed or carried again then.
                    for _ in 0..20 {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        match crate::direct_uses::pending(&pool).await {
                            Ok(p) if p.is_empty() => break,
                            Ok(_) => {
                                let _ = crate::direct_uses::confirm(&pool).await;
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(e) => println!("  direct      the `--direct` uses could not be read: {e}"),
            }
        });
    }

    // The deploy channel. Its refusal policy is already written and this
    // only has to obey it: a node that cannot load the new version must not
    // stop serving the old one, and the refusal is an operator alert, not
    // an outage.
    let pin_every =
        crate::versions::pins_reconcile_from_env().map_err(|detail| BootRefusal::Invalid {
            var: crate::versions::PINS_RECONCILE_ENV,
            detail,
        })?;
    let deploys = spawn_deploy_listener(&rt, pin_every).await;

    // **The rollout worker** (`plan-versions.md` §3.7, increment 10). Every
    // node ticks; the one that takes the rollout lock leads that tick, so a
    // second node goes on when the leader dies.
    let rollout_every =
        crate::rollouts::tick_from_env().map_err(|detail| BootRefusal::Invalid {
            var: crate::rollouts::TICK_ENV,
            detail,
        })?;
    {
        let ops = crate::apply_op::DeploymentOps::recording(
            rt.pool.clone(),
            rt.spaces.pools().clone(),
            &rt.space.0,
            Some(rt.access.recorder.clone()),
        );
        let node = rt.node_status.node();
        let metrics = rt.metrics.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(rollout_every);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                // Every node adds what it counted for the moved tenants,
                // so the leader judges a first stage's health over the
                // whole deployment (increment 10c).
                let totals = metrics.observed_cost().per_space_totals();
                if let Err(e) =
                    crate::rollout_strategies::report(&ops.pool, &node, &totals, now_secs()).await
                {
                    eprintln!("rollout: this node's health counts were not added ({e})");
                }
                match crate::rollouts::tick(&ops, &node, now_secs()).await {
                    Ok(t) => {
                        for line in t.log_lines() {
                            println!("{line}");
                        }
                    }
                    Err(e) => eprintln!("rollout: this turn did not run ({e}); the next one tries"),
                }
            }
        });
    }

    // This node's row in `$nodes`, from now until shutdown. The access
    // engine was built for the boot's version in `assemble`, so the door
    // serves it from here.
    rt.node_status
        .serving(&rt.deployment.current().version)
        .await;
    let heartbeat = rt.node_status.spawn_heartbeat();

    // When a sealed value last opened, per key epoch: loaded now so the
    // time from before this restart shows on `/health/deep`, and written at
    // most once per interval (never per read) and again at shutdown.
    let decrypt_secs = crate::settings_declared::DECRYPT_SEEN.read()?;
    let decrypts = rt.metrics.decrypts().clone();
    if let Err(e) = crate::decrypt_seen::DecryptLedger::ensure_table(&rt.pool).await {
        eprintln!("decrypt times: table not created ({e})");
    }
    if let Err(e) = decrypts.load(&rt.pool).await {
        eprintln!("decrypt times: not loaded ({e})");
    }
    let decrypt_flusher =
        decrypts.spawn_flusher(rt.pool.clone(), Duration::from_secs(decrypt_secs));

    // A process that stopped while it was making a person's own tenant left
    // its row `provisioning`. Each is made again now, on a task of its own:
    // every step of a provision can be run twice for one tenant (reported
    // fix slow-passkey-signup, owner 2026-10-21).
    if let Some(signup) = rt.platform.auth.as_ref().and_then(|a| a.signup()) {
        let resumed = signup.tenants.resume_own().await;
        if resumed > 0 {
            println!("  provisioning resumed for {resumed} tenant(s) left part-made");
        }
    }

    let worker_grace = crate::settings_declared::WORKER_SHUTDOWN_GRACE.read_duration()?;
    let grace = rt.shutdown_grace;
    // The grace bounds the **drain**, never the serving.
    //
    // This used to wrap the whole serve future in `timeout(grace + 1s)`,
    // which made the deployment stop of its own accord that long after it
    // bound, whatever traffic it was carrying, and report it as a drain
    // that overran. Every test here outlives a process by less than the
    // grace, so nothing caught it until the first cluster deployment sat
    // there and died on a timer (2026-09-20).
    //
    // So the signal is observed separately: the serve future runs
    // unbounded until it ends on its own or the signal fires, and only the
    // work after the signal is on a clock.
    let (signalled_tx, signalled) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async move {
        shutdown.await;
        let _ = signalled_tx.send(());
    };
    // `IntoFuture`, not `Future`: the select below needs to hold it across
    // two branches.
    let served = std::future::IntoFuture::into_future(
        // With the peer's address: proxy mode reads it, and nothing else.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown),
    );
    tokio::pin!(served);
    let outcome = tokio::select! {
        finished = &mut served => Ok(finished),
        _ = signalled => {
            // Said at once: a replica with a stale list must not leave its
            // traffic to one that is on its way out.
            let stopping = tokio::time::timeout(Duration::from_secs(2), rt.node_status.stopping());
            let served = tokio::time::timeout(grace + Duration::from_secs(1), served);
            tokio::join!(served, stopping).0
        }
    };

    deploys.abort();
    // Gone from `$nodes`, so an apply does not wait for this node.
    heartbeat.abort();
    rt.node_status.leave().await;
    decrypt_flusher.abort();
    decrypts.flush(&rt.pool).await;

    let bounded_out = match outcome {
        Ok(Ok(())) => false,
        Ok(Err(e)) => return Err(BootRefusal::Serve(e.to_string())),
        Err(_) => {
            eprintln!(
                "shutdown: in-flight requests did not finish within {}s — \
                 terminationGracePeriodSeconds must exceed ORDO_SHUTDOWN_GRACE_SECS \
                 plus ORDO_WORKER_SHUTDOWN_GRACE_SECS",
                grace.as_secs()
            );
            true
        }
    };

    // 3 — cancel the workers and run every final act, BEFORE the drain
    // flushes: M1's partial period belongs in the record the drain is about
    // to write. `shutdown` also releases leadership explicitly, which is
    // what lets the replacement replica take over in milliseconds rather
    // than at TCP timeout.
    //
    // Called through the `Arc`, on `&self`. This was
    // `if let Some(s) = Arc::into_inner(supervisor)`, and `PlatformState`
    // holds a clone of the same `Arc` so `/health/deep` can answer the
    // census, so `into_inner` returned `None` every time: the workers were
    // never cancelled, no final act ran, leadership was released only when
    // the process's socket closed, and the shipped binary printed nothing
    // about any of it and exited 0. `tests/runtime.rs` now asserts the
    // count and its position relative to the drain.
    let acts = supervisor.shutdown(worker_grace).await;
    println!("shutdown: {acts} worker final act(s) ran");

    // 4 — after the door has stopped and after the workers have. Flushing
    // before either has stopped flushes a moving target. The number is
    // logged because a bounded, known loss of audit record belongs in the
    // log rather than in nobody's memory.
    let Runtime { secdrain, .. } = rt;
    match secdrain.shutdown().await {
        Ok(n) => println!("shutdown: security drain flushed {n} entries"),
        Err(e) => eprintln!("shutdown: security drain did not flush cleanly: {e}"),
    }

    if bounded_out {
        Err(BootRefusal::Serve("shutdown exceeded its grace".into()))
    } else {
        Ok(())
    }
}

/// The whole HTTP surface [`serve`] binds, wrapped in the CORS allowlist
/// when `ORDO_CORS_ORIGINS` is set: the op door, the blob routes when
/// a store is configured, and the platform routes over `rt.platform`.
///
/// Public so a test can bind exactly what the binary binds, with a
/// supervisor of its own attached through
/// [`crate::serve::PlatformState::with_supervisor`].
///
/// `router_with_blobs` when a store is configured, `router` when there is
/// none. Two builders rather than one that takes an `Option`, because the
/// body limits differ: the op route is capped at a JSON envelope's size and
/// the upload route at the object cap, and a single `.layer()` over the
/// merged tree would have to choose one of them for both.
///
/// A deployment with no store reaches this only for a program that declares
/// no stored blob field (`assemble` refuses otherwise), so an absent blob
/// route is a program with no files, not a door with a hole.
pub fn door(rt: &Runtime) -> axum::Router {
    let ops = ordo_api::router(rt.api.clone());
    let app = match rt.blobs.clone() {
        Some(blobs) => ordo_api::router_with_blobs(rt.api.clone(), blobs),
        None => ops,
    }
    // `GET /download`: a person's own data as one zip (`ordo_api::download`).
    // Files come through the blob port when a store is configured.
    .merge(ordo_api::download::router(
        rt.api.clone(),
        rt.blobs.clone(),
        rt.download.clone(),
    ))
    // `POST /fn/<name>`: backend functions, through the same door.
    .merge(ordo_api::function_routes(
        rt.api.clone(),
        rt.functions.clone(),
    ))
    // Everything above serves the app; the platform routes below do not.
    .route_layer(axum::middleware::from_fn_with_state(
        rt.platform.deployment.clone(),
        refuse_without_a_program,
    ))
    .merge(crate::serve::platform_router(rt.platform.clone()));
    // An API key sent from a browser is refused here, on every route, inside
    // the CORS layer so the page can read why.
    let app = crate::grant_key_browsers::apply(app, rt.access.clone());
    // Proxy mode's pacer, inside the CORS layer so a preflight is never
    // slowed. `None` changes nothing.
    let app = crate::proxy::apply(app, rt.pacer.clone());
    // Outermost, so the preflight is answered before routing and every
    // route's response carries the same headers. `None` changes nothing.
    ordo_api::cors::apply_layers(
        app,
        ordo_api::cors::Cors {
            deployment: rt.cors.clone(),
            tenants: (rt.tenant_origins.max() > 0)
                .then(|| rt.tenant_origins.clone() as Arc<dyn ordo_api::cors::TenantOrigins>),
            public_ops: Some(rt.api.registry.clone() as Arc<dyn ordo_api::cors::PublicOps>),
        },
    )
}

/// **A deployment with no program does not serve the app** (owner,
/// 2026-12-27): a plain `503`, which says nothing about why. The boot report
/// gives the deployment owner the reason, once. The ops that act on the
/// deployment itself still answer, since one of them applies a program.
async fn refuse_without_a_program(
    State(deployment): State<Arc<Deployment>>,
    request: Request,
    next: Next,
) -> Response {
    let on_deployment = request
        .uri()
        .path()
        .strip_prefix("/op/")
        .is_some_and(acts_on_the_deployment);
    // Pins outlive an active version this release cannot load: their
    // tenants are still served (`plan-versions.md` §2.8).
    let nothing_to_serve =
        deployment.current().version.is_empty() && deployment.pins().by_space.is_empty();
    if nothing_to_serve && !on_deployment {
        return ApiError::new(ErrorCode::SpaceUnavailable, "service unavailable").into_response();
    }
    next.run(request).await
}

/// SIGTERM and SIGINT. Orchestrators send the first; a terminal sends the
/// second.
///
/// A plain function returning the future, so that both handlers are
/// installed when it is called rather than when the future is first
/// polled. See the call site for why that matters.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let term = signal(SignalKind::terminate()).ok();
        let int = signal(SignalKind::interrupt()).ok();
        async move {
            let (Some(mut term), Some(mut int)) = (term, int) else {
                return std::future::pending().await;
            };
            tokio::select! {
                _ = term.recv() => println!("shutdown: SIGTERM"),
                _ = int.recv() => println!("shutdown: SIGINT"),
            }
        }
    }
    #[cfg(not(unix))]
    {
        async move {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
