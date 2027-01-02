//! The supervisor: build the worker set this deployment can run, and start it.

use std::sync::Arc;
use std::time::Duration;

use crate::supervisor::{Plan, Worker};
use crate::workers::*;

use super::assemble::Runtime;
use super::config::BootRefusal;
use super::now_secs;

/// Build the worker set this deployment can actually run, and start it.
///
/// **Enabling conditions are the census.** Every worker whose condition
/// does not hold gets a `DISABLED` line naming the variable or the missing
/// piece — obligation 8 — because a feature that is off and unmentioned is
/// a feature an operator believes is on.
pub(super) async fn start_supervisor(
    rt: &Runtime,
) -> Result<Arc<crate::supervisor::Supervisor>, BootRefusal> {
    // Before anything registers a cursor: `register_listener` writes a
    // `$logconsumers` row, and `ensure_platform_tables` deliberately does
    // not create that table.
    crate::supervisor::bootstrap(&rt.pool)
        .await
        .map_err(|e| BootRefusal::Database(e.to_string()))?;

    let mut census = Census::default();

    let listeners = Arc::new(rt.triggers.listeners.clone());
    let clock = Arc::new(rt.triggers.clock.clone());

    tenant_workers(rt, &mut census);
    refresh_workers(rt, &mut census);
    auth_workers(rt, &mut census);
    removal_workers(rt, &mut census)?;

    // A deployment whose routines follow the program runs every trigger
    // worker, idle while the active version declares none, so a version
    // switch that adds a routine starts it with no restart.
    let follows = rt.routines.follows_program();
    trigger_workers(rt, &mut census, &listeners, &clock, follows).await?;
    checkpoint_workers(rt, &mut census).await?;
    security_stream_workers(rt, &mut census);
    let external = drain_external(rt);
    storage_workers(rt, &mut census);
    let Census { workers, disabled } = census;

    // `ORDO_WORKERS` is the role switch `implementation.md`'s "one binary,
    // role by config" names: a worker pod runs the same image with a subset
    // and no traffic routed to it.
    let allow = std::env::var("ORDO_WORKERS")
        .ok()
        .map(|s| crate::trigger_runs::allowed(&s));

    // §3.4's per-worker tick overrides. Read here beside `ORDO_WORKERS` and
    // `ORDO_WORKER_PRUNE`, and refused rather than defaulted when
    // unreadable: a variable an operator set and the process ignored is
    // worse than one it never read.
    let ticks =
        crate::supervisor::tick_overrides(workers.iter().map(|w| w.name())).map_err(|detail| {
            BootRefusal::Invalid {
                var: "ORDO_WORKER_<NAME>_TICK_MS",
                detail,
            }
        })?;

    if ticks.contains_key(crate::trigger_runs::RENEW) {
        return Err(BootRefusal::Invalid {
            var: "ORDO_WORKER_<NAME>_TICK_MS",
            detail: format!(
                "`{}` takes no tick: it renews every third of {}. Unset its tick and set that",
                crate::trigger_runs::RENEW,
                crate::trigger_runs::LEASE_ENV
            ),
        });
    }

    if ticks.contains_key(crate::workers::QUOTAS_REFRESH) {
        return Err(BootRefusal::Invalid {
            var: "ORDO_WORKER_<NAME>_TICK_MS",
            detail: format!(
                "`{}` takes no tick: it runs after each `usage.flush`, every {}. Unset its tick \
                 and set that",
                crate::workers::QUOTAS_REFRESH,
                crate::settings_declared::USAGE_FLUSH.name
            ),
        });
    }

    let mut limits = std::collections::HashMap::new();
    for list in &crate::door_lists::DOOR_LISTS {
        let given = list.limit.read_given()?;
        let Some(job) = workers.iter().find(|w| w.name() == list.job) else {
            continue;
        };
        let every = crate::supervisor::resolve_tick(job.cadence(), ticks.get(list.job).copied());
        let limit = list
            .limit_for(given, every)
            .map_err(|detail| BootRefusal::Invalid {
                var: list.limit.name,
                detail,
            })?;
        limits.insert(list.job, limit);
    }
    let switch = |var, unset| {
        ordo_env::switch(var, unset).map_err(|detail| BootRefusal::Invalid { var, detail })
    };
    let serve = switch(crate::door_lists::SERVE_WHEN_STALE, false)?;
    let takes_traffic = switch(crate::door_lists::TAKES_TRAFFIC, true)?;

    crate::supervisor::Supervisor::start(
        rt.pool.clone(),
        rt.keys.clone(),
        rt.deployment.clone(),
        rt.metrics.clone(),
        rt.space.clone(),
        rt.pg.clone(),
        Plan {
            workers,
            allow,
            disabled,
            external,
            listeners: listeners.iter().map(|l| l.key()).collect(),
            lists: Some(crate::door_lists::ListWatch {
                limits,
                serve,
                takes_traffic,
                unread: (!rt.second_levels.were_read())
                    .then_some(crate::door_lists::SECOND_STEP_JOB)
                    .into_iter()
                    .collect(),
                node: rt.node_status.clone(),
                stream: rt.access.recorder.clone(),
            }),
            timing: crate::supervisor::Timing {
                quarantine_after: crate::settings_declared::WORKER_QUARANTINE_AFTER.read()?,
                retry_max: crate::settings_declared::WORKER_RETRY_MAX.read_duration()?,
                busy_raise_after: crate::settings_declared::WORKER_BUSY_RAISE.read_duration()?,
                step_down: crate::settings_declared::LEADER_STEP_DOWN.read_duration()?,
                lost: crate::settings_declared::LEADER_LOST.read_duration()?,
                settle: crate::settings_declared::WORKER_SETTLE.read_duration()?,
                ..Default::default()
            },
            ticks,
        },
    )
    .await
    .map(Arc::new)
    .map_err(BootRefusal::Database)
}

/// The worker set as it is built: what will run, and what will not with
/// the reason the census prints.
#[derive(Default)]
struct Census {
    workers: Vec<Arc<dyn Worker>>,
    disabled: Vec<(String, String)>,
}

/// The tenant lifecycle workers: provisions that stopped, deleted tenants'
/// databases, stalled setups, and a tenant following the program.
fn tenant_workers(rt: &Runtime, census: &mut Census) {
    let Census { workers, .. } = census;

    // 11-15: time out a provision that stopped part way, so a stuck tenant
    // becomes visible in `tenants::troubled` rather than sitting in
    // `provisioning` until somebody goes looking. It only marks; releasing
    // the resources is `std.space.reap`, which a person calls.
    //
    // Unconditional, and **outside** the listener branch below, which is
    // where it used to be: every deployment creates tenants, no deployment
    // declares a listener until 12a lands, so registering it beside the
    // trigger workers meant it never ran anywhere and the census did not
    // name it as not running either. Tenant reconciliation has nothing to
    // do with trigger listeners.
    workers.push(Arc::new(crate::workers::ProvisioningReconciler::from_env()));

    // Owner, 2026-11-30: a deleted tenant's own database is dropped once
    // its erasure is done. `std.space.delete` tries at once; this finds
    // the ones whose drop failed and tries again, by name in the log.
    let has_keys = crate::custody_probe(rt.deployment.clone());
    workers.push(Arc::new(crate::tenant_erased::DeletedFinisher::new(
        Arc::new(
            crate::tenant_erased::Finisher::new(
                rt.pool.clone(),
                rt.credentials.clone(),
                ordo_exec::PoolConfig::from_env(),
                crate::tenant_erased::Finisher::grace_from_env(),
            )
            .asking(Arc::new(move |space: &str| !has_keys(space))),
        ),
        crate::tenant_erased::DeletedFinisher::period_from_env(),
        rt.access.recorder.clone(),
    )));

    // Owner, 2026-10-21: every running server sweeps for stalled setups of
    // a person's own tenant and keeps trying them, under a lease so two
    // servers never run one. It also reports a stuck one.
    if let Some(signup) = rt.platform.auth.as_ref().and_then(|a| a.signup()) {
        workers.push(Arc::new(crate::tenant_setup::TenantSetupSweep::new(
            signup.tenants.clone(),
        )));
    }

    // 25i: a tenant's database follows the program. Every replica runs it,
    // because every replica holds its own register of closed tenants and
    // lifts its own; the DDL itself is one replica's, under the apply lock.
    workers.push(Arc::new(crate::tenant_forward::TenantCatchUp {
        catchup: rt.catchup.clone(),
        every: crate::tenant_forward::TenantCatchUp::period_from_env(),
    }));
}

/// The workers that re-read on a timer what another replica may have
/// changed: access, sessions, pauses, second-step levels, tenant origins.
fn refresh_workers(rt: &Runtime, census: &mut Census) {
    let Census { workers, disabled } = census;

    // S6-004: who may reach what is re-read on a timer, so a member who is
    // removed or suspended stops being served within one period and no
    // deployment is restarted over it. Unconditional for the reconciler's
    // reason: every deployment has members.
    workers.push(Arc::new(crate::workers::AccessRefresh {
        access: rt.access.clone(),
        token_secret: rt.token_secret,
        delegations: rt.delegations.clone(),
        credentials: rt.credentials.clone(),
        every: crate::workers::AccessRefresh::period_from_env(),
    }));
    workers.push(Arc::new(crate::workers::LiveUpdatesRefresh {
        bus: rt.pg_bus.clone(),
        every: crate::workers::AccessRefresh::period_from_env(),
    }));

    // A second replica learns of a logout, and of every session ended, by
    // re-reading the deny list. The list answers from memory, so without
    // this it changes only on restart. Present when authentication is: that
    // is when there is a list to read.
    if let Some(store) = rt
        .platform
        .auth
        .as_ref()
        .and_then(|a| a.session_store.clone())
    {
        workers.push(Arc::new(crate::workers::SessionsRefresh {
            store: store.clone(),
            every: crate::workers::SessionsRefresh::period_from_env(),
        }));
        workers.push(Arc::new(crate::workers::SessionsSweep {
            store,
            renewals: rt
                .platform
                .auth
                .as_ref()
                .and_then(|a| a.remember.as_ref())
                .map(|r| r.store.clone()),
            policies: rt.platform.auth.as_ref().and_then(|a| a.policy.clone()),
            every: crate::workers::SessionsRefresh::period_from_env(),
        }));
    } else {
        for name in ["sessions.refresh", "sessions.sweep"] {
            disabled.push((
                name.into(),
                "no authentication method is configured, so there is no deny list to re-read"
                    .into(),
            ));
        }
    }

    // A second replica learns of a level a tenant's owner set by re-reading
    // it. The door answers from memory, so without this it changes only on
    // restart.
    // 27ar: every replica reloads its pause register on the access refresh
    // period, the ceiling for a missed announcement.
    workers.push(Arc::new(crate::workers::PauseRefresh {
        spaces: rt.spaces.clone(),
        every: crate::workers::AccessRefresh::period_from_env(),
    }));

    workers.push(Arc::new(crate::workers::SecondStepLevelsRefresh {
        levels: rt.second_levels.clone(),
        every: crate::workers::AccessRefresh::period_from_env(),
    }));

    // A tenant's own CORS origins, set on another replica, reach this one
    // on the same period.
    if rt.tenant_origins.max() > 0 {
        workers.push(Arc::new(crate::workers::TenantOriginsRefresh {
            origins: rt.tenant_origins.clone(),
            every: crate::workers::AccessRefresh::period_from_env(),
        }));
    }
}

/// The mail outbox and the sign-in sweeps: ceremonies and recoveries.
fn auth_workers(rt: &Runtime, census: &mut Census) {
    let Census { workers, disabled } = census;

    // The mail outbox, drained. Present when the app developer configured a
    // channel (`plan-auth-federated.md` §7.6); off by default.
    match &rt.mail {
        Some(channel) => workers.push(Arc::new(crate::mail::MailSend {
            mailer: channel.mailer.clone(),
            composers: Arc::new(crate::mail::boot_composers(
                rt.platform.auth.as_ref().and_then(|a| {
                    a.email
                        .clone()
                        .or_else(|| a.contact().and_then(|c| c.codes().cloned()))
                }),
            )),
            policy: channel.policy.clone(),
        })),
        None => disabled.push((
            crate::mail::WORKER_NAME.into(),
            "ORDO_MAIL_KIND is not set, so the deployment sends no mail".into(),
        )),
    }

    // The open-ceremony table, swept of what expired. Present when
    // authentication is: that is when the table has a writer.
    match rt.platform.auth.as_ref().and_then(|a| a.ceremonies.clone()) {
        Some(store) => workers.push(Arc::new(crate::workers::CeremonySweep {
            store,
            email: rt
                .platform
                .auth
                .as_ref()
                .and_then(|a| {
                    a.email
                        .clone()
                        .or_else(|| a.contact().and_then(|c| c.codes().cloned()))
                })
                .map(|e| e.store()),
            tickets: rt.platform.auth.as_ref().and_then(|a| a.tickets()),
            every: Duration::from_secs(crate::workers::CeremonySweep::DEFAULT_SECS),
        })),
        None => disabled.push((
            "auth.ceremony.sweep".into(),
            "no authentication method is configured, so no ceremony is ever open".into(),
        )),
    }

    // The end of a recovery's contest window: the passkeys it retired are
    // removed, their public keys with them. Present when recovery is.
    match rt
        .platform
        .auth
        .as_ref()
        .filter(|a| a.recovery().is_some() && a.passkey.is_some())
    {
        Some(auth) => workers.push(Arc::new(crate::workers::RecoverySweep {
            auth: auth.clone(),
            every: Duration::from_secs(crate::workers::RecoverySweep::DEFAULT_SECS),
        })),
        None => disabled.push((
            "auth.recovery.sweep".into(),
            "no passkey authentication is configured, so no recovery retires a passkey".into(),
        )),
    }
}

/// The removal sweeps: deleted accounts, unadmitted registrations, and
/// backend function runs. Each refuses the boot on a bad setting.
fn removal_workers(rt: &Runtime, census: &mut Census) -> Result<(), BootRefusal> {
    let Census { workers, disabled } = census;

    // The seats the delete request could not mark, whatever the setting
    // below: a deleted account's seats are marked under each of them.
    match rt.platform.auth.as_ref().and_then(|a| a.account()) {
        Some(accounts) => workers.push(Arc::new(crate::account_removal::AccountSeats::new(
            accounts.release.clone(),
            rt.access.recorder.clone(),
        ))),
        None => disabled.push((
            crate::account_removal::AccountSeats::NAME.into(),
            "no authentication method is configured, so nobody deletes an account".into(),
        )),
    }

    // 2026-10-06: a deleted account's data, removed when the app developer
    // said so. The worker follows the setting in force (ask 12): under
    // `<n>d` it removes accounts past `deleted_at + n days`; under `now` its
    // boot pass removes everyone still waiting (the request removes at
    // once); under `never` nothing is ever due, so it is not started.
    match crate::account_removal::Removal::from_env() {
        Ok(
            removal @ (crate::account_removal::Removal::AfterDays(_)
            | crate::account_removal::Removal::Now),
        ) => {
            workers.push(Arc::new(crate::account_removal::AccountRemovalSweep {
                stream: rt.access.recorder.clone(),
                every: Duration::from_secs(
                    crate::account_removal::AccountRemovalSweep::DEFAULT_SECS,
                ),
                removal,
            }));
        }
        Ok(_) => disabled.push((
            crate::account_removal::AccountRemovalSweep::NAME.into(),
            "ORDO_ACCOUNT_REMOVAL is `never`, so no deleted account is removed".into(),
        )),
        Err(detail) => {
            return Err(BootRefusal::Invalid {
                var: crate::account_removal::REMOVAL_ENV,
                detail,
            })
        }
    }

    // E4: the sweep of registrations no tenant admitted. On by default, at
    // 90 days (owner, 2026-09-29); the variable overrides the lifetime and
    // the census names the value in use.
    match crate::registrations::ttl_from_env() {
        // The sweep reads `$principal`, which boot creates only when an
        // authentication method is configured. Without one there is no
        // directory to sweep, the same condition `auth.recovery.sweep` and
        // `auth.ceremony.sweep` wait on.
        Ok(_) if rt.platform.auth.is_none() => disabled.push((
            crate::registrations::RegistrationSweep::NAME.into(),
            "no authentication method is configured, so there is no identity directory to sweep"
                .into(),
        )),
        Ok(ttl_secs) => {
            println!(
                "  registrations {}",
                crate::registrations::describe_ttl(ttl_secs)
            );
            // A guest's own lifetime, when the deployment set one. Read
            // again here; `auth_from_env` already refused a bad value.
            let guest_ttl_secs =
                crate::auth::guest::GuestConfig::from_vars(&|k: &str| std::env::var(k).ok())
                    .ok()
                    .and_then(|g| g.ttl_secs);
            if let Some(g) = guest_ttl_secs {
                println!("  registrations: a guest that claimed nothing is kept {g}s");
            }
            let every = crate::registrations::RegistrationSweep::period_for(
                guest_ttl_secs.map_or(ttl_secs, |g| g.min(ttl_secs)),
            );
            workers.push(Arc::new(crate::registrations::RegistrationSweep {
                pools: rt.spaces.pools().clone(),
                stream: rt.access.recorder.clone(),
                ttl_secs,
                guest_ttl_secs,
                every,
            }));
        }
        Err(detail) => {
            return Err(BootRefusal::Invalid {
                var: "ORDO_AUTH_REGISTRATION_TTL_SECS",
                detail,
            })
        }
    }

    // Backend functions: runs and their logs are kept
    // `ORDO_FN_RUN_RETENTION_DAYS` days, 14 by default (plan §10). Always
    // started: a version switch may add a function with no restart, and a
    // pass over a deployment with no `$fnruns` does nothing.
    match crate::fn_runs::retention_from_env() {
        Ok(keep_days) => workers.push(Arc::new(crate::fn_runs::FnRunSweep {
            keep_days,
            keep_skips_days: ordo_exec::skips::SKIPS_RETENTION.checked(),
            every: Duration::from_secs(crate::fn_runs::FnRunSweep::DEFAULT_SECS),
        })),
        Err(detail) => {
            return Err(BootRefusal::Invalid {
                var: crate::fn_runs::RETENTION_ENV,
                detail,
            })
        }
    }
    Ok(())
}

/// The trigger workers, with every listener's cursor and the clock
/// registered first.
async fn trigger_workers(
    rt: &Runtime,
    census: &mut Census,
    listeners: &Arc<Vec<ordo_exec::triggers::Listener>>,
    clock: &Arc<Vec<ordo_exec::triggers::ClockRoutine>>,
    follows: bool,
) -> Result<(), BootRefusal> {
    let Census { workers, disabled } = census;

    if listeners.is_empty() && !follows {
        for w in ["triggers.drain", "triggers.batch"] {
            disabled.push((
                w.into(),
                "the program declares no routine woken by a change".into(),
            ));
        }
    } else {
        // The cursor first: `register_listener` pins the pruning floor, and
        // a listener that drained before it registered would be a listener
        // whose at-least-once guarantee starts at whatever the floor
        // happened to be.
        let now = now_secs();
        match &rt.triggers.tenants {
            // The program's routines: every tenant known now gets a cursor
            // at the head of its chain, before the door opens.
            Some(tenants) => {
                let all = tenants.list(&rt.pool).await;
                for space in all.map_err(|e| BootRefusal::Database(e.to_string()))? {
                    let pool = match tenants.spaces.pool_of(&space).await {
                        Ok(p) => p,
                        Err(e) => {
                            eprintln!("triggers: tenant {space} not reached at boot: {e}");
                            continue;
                        }
                    };
                    // The drain registers it when it next reaches it, and
                    // sets it aside while that fails.
                    if let Err(e) = tenants.register(&pool, &space, listeners, true, now).await {
                        eprintln!("triggers: tenant {space} not registered at boot: {e}");
                    }
                }
            }
            None => {
                for l in listeners.iter() {
                    ordo_exec::triggers::register_listener(
                        &rt.pool,
                        &ordo_commandlog::SpaceId(rt.space.0.clone()),
                        l,
                        0,
                        now,
                    )
                    .await
                    .map_err(|e| BootRefusal::Database(e.to_string()))?;
                }
            }
        }
        workers.push(Arc::new(TriggersDrain {
            live: rt.routines.clone(),
            store: ordo_exec::commandlog::PgStore::new(
                rt.pool.clone(),
                tokio::runtime::Handle::current(),
            ),
        }));
        workers.push(Arc::new(TriggersBatch::new(rt.routines.clone())));
    }

    // The `ORDO_TRIGGERS_*` settings and `ORDO_PG_QUEUE_POOL_SIZE`, refused
    // whether or not a routine is declared.
    let env = |k: &str| std::env::var(k).ok();
    let invalid = |(var, detail)| BootRefusal::Invalid { var, detail };
    let ceiling = crate::functions::FnSettings::from_vars(&env)
        .map_err(invalid)?
        .wall_ceiling_secs;
    let claims = crate::trigger_runs::ClaimSettings::from_vars(&env, ceiling).map_err(invalid)?;
    if rt.triggers.handler.is_some() {
        crate::routines::ensure_tables(&rt.pool)
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
    }
    if rt.triggers.handler.is_some() || follows {
        // The tables are made. Held to its size, and closed when idle.
        let queue = ordo_exec::Pool::connect_without_ddl(claims.queue_pool(&rt.pg))
            .await
            .map_err(|e| BootRefusal::Database(e.to_string()))?;
        workers.extend(crate::trigger_runs::workers(
            rt.routines.clone(),
            claims,
            queue,
        ));
    } else {
        disabled.push((
            "triggers.runner".into(),
            "the program declares no routine (checklist 12a)".into(),
        ));
    }

    if clock.is_empty() && !follows {
        disabled.push((
            "triggers.clock".into(),
            "the program declares no clock routine".into(),
        ));
    } else {
        if !clock.is_empty() {
            let now = rt.pool.now_secs().await;
            let now = now.map_err(|e| BootRefusal::Database(e.to_string()))?;
            ordo_exec::triggers::register_clock(&rt.pool, clock, now)
                .await
                .map_err(|e| BootRefusal::Database(e.to_string()))?;
        }
        workers.push(Arc::new(TriggersClock::new(rt.routines.clone())));
    }
    Ok(())
}

/// The command log's checkpoint, attestation and attestation delivery,
/// present when `ORDO_CHECKPOINT_KEY` is.
async fn checkpoint_workers(rt: &Runtime, census: &mut Census) -> Result<(), BootRefusal> {
    let Census { workers, disabled } = census;

    match &rt.checkpoint_signer {
        Some(signer) => {
            workers.push(Arc::new(CommandlogCheckpoint {
                signer: signer.clone(),
                policy: rt.checkpoint_policy,
                witness: rt.witness.clone(),
                pools: rt.spaces.pools().clone(),
                key_change: key_change_from_env(),
            }));
            workers.push(Arc::new(CommandlogAttest::new(
                signer.clone(),
                rt.checkpoint_policy,
                rt.spaces.pools().clone(),
            )));
            // The delivery loop for what those two publish. Not started as
            // its own `AttestDelivery` task: two loops over one outbox
            // would claim against each other.
            match crate::attestdrain::DeliveryConfig::from_env(
                ordo_commandlog::SpaceId(rt.space.0.clone()),
                rt.spaces.pools().clone(),
            ) {
                Ok(cfg) => {
                    ordo_exec::webhook::ensure_tables(&rt.pool)
                        .await
                        .map_err(|e| BootRefusal::Database(e.to_string()))?;
                    workers.push(Arc::new(AttestDeliver {
                        cfg,
                        health: Arc::new(crate::attestdrain::DeliveryHealth::default()),
                    }));
                }
                // A malformed `ORDO_EGRESS_DENY_CIDRS` is an error, not a
                // warning: a silently-dropped pod CIDR lets a sink reach
                // the cluster's own service network.
                Err(e) => {
                    return Err(BootRefusal::Invalid {
                        var: "ORDO_EGRESS_DENY_CIDRS",
                        detail: e,
                    })
                }
            }
        }
        None => {
            for w in [
                "commandlog.checkpoint",
                "commandlog.attest",
                "attest.deliver",
            ] {
                disabled.push((w.into(), "ORDO_CHECKPOINT_KEY is not set".into()));
            }
            if let Some(keys) = prune_verifier().filter(|keys| keys.has_earlier()) {
                workers.push(Arc::new(CommandlogKeys {
                    keys,
                    pools: rt.spaces.pools().clone(),
                    key_change: key_change_from_env(),
                }));
            }
        }
    }
    Ok(())
}

/// The security stream's checkpoint and retention workers.
fn security_stream_workers(rt: &Runtime, census: &mut Census) {
    let Census { workers, disabled } = census;

    // The security stream's **checkpoint** cadence, on its own schedule row.
    // This is what makes `ordo verify`'s fourth check — nothing was removed
    // from the end of the stream — reachable in a running deployment rather
    // than only by an operator building a marker by hand. Registered
    // independently of retention below, which is the whole point of the
    // separation: see `workers::SecEventCheckpoint`.
    match (rt.security_checkpoint, rt.secdrain.checkpointer()) {
        (true, Some(checkpointer)) => workers.push(Arc::new(SecEventCheckpoint {
            checkpointer: checkpointer.with_key_change(key_change_from_env()),
            tick: Duration::from_secs(60),
        })),
        (true, None) => disabled.push((
            "secevent.checkpoint".into(),
            rt.secdrain
                .health()
                .checkpoint_note()
                .unwrap_or_else(|| "the security drain holds no checkpoint signer".into()),
        )),
        (false, _) => disabled.push((
            "secevent.checkpoint".into(),
            "there is no security checkpoint key (ORDO_SECURITY_CHECKPOINT_KEY, see the boot \
             log), so nothing signs the head of any \
             security stream and entries removed from the END of one are undetectable"
                .into(),
        )),
    }

    // Security-stream retention, on its own schedule row and only with the
    // key a lawful cut point is signed with. The drain was started with
    // `supervised_retention`, so this worker is the only thing that runs the
    // pass; a key that is set and does not parse leaves the drain with no
    // retainer, and the drain's own note says why.
    match (rt.security_checkpoint, rt.secdrain.retainer()) {
        (true, Some(retainer)) => workers.push(Arc::new(SecEventRetain {
            retainer,
            tick: Duration::from_secs(60),
        })),
        (true, None) => disabled.push((
            "secevent.retain".into(),
            rt.secdrain
                .health()
                .retention_note()
                .unwrap_or_else(|| "the security drain holds no retention signer".into()),
        )),
        (false, _) => disabled.push((
            "secevent.retain".into(),
            "there is no security checkpoint key: ORDO_SECURITY_CHECKPOINT_KEY does not parse, \
             or the one made at first boot could not be opened (see the boot log)"
                .into(),
        )),
    }
}

/// The security drain, reported in the census as an external.
fn drain_external(rt: &Runtime) -> Vec<crate::supervisor::External> {
    // `secevent.drain` is in the census and is not a supervised worker.
    //
    // §3.4 asks for it to be wrapped in the `Worker` shape, and it is
    // reported here instead, because adopting it would change three things
    // the drain guarantees and the plan says R3 must not change:
    //
    // - **It starts before the door and outlives the supervisor.** The
    //   drain starts in `assemble`, so a denial recorded by the first
    //   request is already headed for the database, and it flushes at §1.5
    //   step 4, after the workers have stopped. A supervised worker starts
    //   in `serve` and stops at step 3.
    // - **Its final flush is fallible and reported.** `shutdown()` returns
    //   what it wrote or the fault; `on_shutdown` runs inside the
    //   supervisor's grace and its error is a log line.
    // - **It must never be quarantined.** A supervised worker tries slowly
    //   after ten consecutive failures. The drain failing ten times is a
    //   database outage, and slowing it then would turn a bounded, declared loss
    //   (the outbox bound, `EventsDropped`) into an unbounded silent one.
    //   The drain already has its own answer to a failing store:
    //   `failing_since` and `degraded` on `/health/deep`.
    //
    // So it appears as an `External`: in the census with `supervised:
    // false`, beside its own counters.
    let drain_health = rt.secdrain.health();
    vec![crate::supervisor::External {
        name: "secevent.drain",
        health: Arc::new(move || {
            serde_json::json!({
                "appended": drain_health.appended(),
                "failures": drain_health.failures(),
                "pruned": drain_health.pruned(),
            })
        }),
    }]
}

/// Pruning, re-sealing, the storage sweep and the usage ledger.
fn storage_workers(rt: &Runtime, census: &mut Census) {
    let Census { workers, disabled } = census;

    // Pruning is the one worker whose failure mode is destructive rather
    // than delayed, so it is one deliberate variable and it needs the
    // verifying key: a prune verifies the cut point and the prefix it is
    // about to destroy.
    let prune_on = ordo_env::switch_on("ORDO_WORKER_PRUNE", false);
    match (prune_on, prune_verifier()) {
        (true, Some(verifier)) => workers.push(Arc::new(CommandlogPrune {
            verifier,
            policy: rt.checkpoint_policy,
            period: Duration::from_secs(3600),
        })),
        (true, None) => disabled.push((
            "commandlog.prune".into(),
            "ORDO_WORKER_PRUNE is set but ORDO_CHECKPOINT_KEY_ID / \
             ORDO_CHECKPOINT_PUBKEY are not — a prune verifies what it destroys"
                .into(),
        )),
        (false, _) => disabled.push((
            "commandlog.prune".into(),
            "ORDO_WORKER_PRUNE is not set (pruning stays an operator act)".into(),
        )),
    }

    // K1: the re-seal worker, always registered. It idles on one indexed
    // read per tick until `ordo keys rotate` or `ordo keys reseal` enqueues
    // a pass, and it records completion in the space's own security
    // stream, which is the recorder the door already drains into.
    workers.push(Arc::new(KeysReseal::from_env(
        Some(rt.access.recorder.clone()),
        rt.stores.clone(),
        rt.spaces.pools().clone(),
    )));

    // Stored answers past the window, in every database. Always registered:
    // every deployment keeps answers.
    workers.push(Arc::new(AnswersSweep::from_env(rt.spaces.pools().clone())));

    // 18p U8: the storage sweep, on the one deployment-wide cadence the
    // owner ruled (D-S3, `ORDO_BLOB_GC_SECS`). It walks every database
    // `rt.spaces` can reach and resolves each space's store through the
    // same resolver the door writes through. Present when a store is: with
    // no `ORDO_BLOB_STORE` there is nothing to collect from, and the census
    // names the variable rather than leaving the worker out.
    match &rt.stores {
        Some(stores) => workers.push(Arc::new(BlobGc {
            spaces: rt.spaces.clone(),
            stores: stores.clone(),
            // The undo horizon setting is pruning's alone.
            policy: ordo_exec::cadence::LogPolicy::DEFAULT,
            period: BlobGc::period_from_env(),
            stream: Some(rt.access.recorder.clone()),
        })),
        None => disabled.push((
            "blob.gc".into(),
            "ORDO_BLOB_STORE is not set, so there is no store to collect from".into(),
        )),
    }

    // 17n M1b: `usage.flush` runs on every replica, gated on the ledger
    // itself rather than on a variable of its own — a deployment that
    // never turned on `ORDO_USAGE_LEDGER` has nothing to flush, and a
    // second variable to keep in step with the first would just be a way
    // for the two to disagree.
    // 17n M1c: `usage.rollup` runs on the leader only, over every database
    // `rt.spaces` can reach. Same gate as `usage.flush` above, for the same
    // reason — there is nothing for either to do with the ledger off.
    if rt.metrics.usage_enabled() {
        let flush = UsageFlush::new(rt.metrics.clone(), rt.replica.clone(), rt.usage_flush);
        match rt.quotas.clone() {
            Some(quotas) => workers.push(Arc::new(QuotasRefresh::new(
                quotas,
                rt.usage_flush,
                flush.written(),
            ))),
            None => disabled.push(("quotas.refresh".into(), "quotas are off".into())),
        }
        workers.push(Arc::new(flush));
        workers.push(Arc::new(UsageRollup::new(
            rt.spaces.clone(),
            rt.usage_rollup,
        )));
    } else {
        disabled.push(("usage.flush".into(), "ORDO_USAGE_LEDGER is off".into()));
        disabled.push(("quotas.refresh".into(), "ORDO_USAGE_LEDGER is off".into()));
        disabled.push(("usage.rollup".into(), "ORDO_USAGE_LEDGER is off".into()));
    }
}

/// The verifying key a prune checks its cut point with: the worker's, and
/// `std.deployment.pruneLog`'s when the caller gives none. It accepts the
/// earlier signing keys too: the cut point and the entry the log begins at may
/// have been signed on two sides of a key change.
pub(super) fn prune_verifier() -> Option<ordo_commandlog::CheckpointVerifier> {
    let id = std::env::var("ORDO_CHECKPOINT_KEY_ID").ok()?;
    let hex = std::env::var("ORDO_CHECKPOINT_PUBKEY").ok()?;
    let earlier = ordo_commandlog::CheckpointVerifier::earlier_from_env(
        ordo_commandlog::sign::EARLIER_PUBKEYS_ENV,
        Some(&id),
    )
    .ok()?;
    ordo_commandlog::CheckpointVerifier::from_public_hex(id, &hex)
        .ok()
        .map(|v| v.with_earlier(earlier))
}
