//! 25i, **the catch-up: a tenant's database follows the program.**
//!
//! An apply reaches the deployment's own database, and through the door it
//! reaches every attached database too ([`crate::apply_op`]). It cannot reach
//! a database that was down at that moment, one whose tenant was created
//! from an older version a moment before the swap, or any database when the
//! apply came from `ordo apply --db`, which by its own contract touches one
//! database. Each of those leaves a tenant whose database records an older
//! version than the one this deployment serves, and the schema comparison
//! ([`crate::spaces::Spaces`], R-S4) holds that tenant closed.
//!
//! This module is what opens it again. It is the **reconciler's tick**, one
//! more worker beside the ones [`crate::workers`] registers, and it needs no
//! new mechanism: the resolver already knows which spaces it is holding
//! closed for a database that is behind ([`Spaces::awaiting_schema`]), and
//! [`Spaces::reconcile`] already lifts a hold the moment the comparison
//! passes. The catch-up supplies the one missing act between the two: it
//! runs [`crate::schema_apply::bring_forward`] on the database.
//!
//! # When it runs
//!
//! - **At boot**, one sweep over every database the resolver lists.
//! - **When this node swaps to a new version** ([`CatchUp::nudge`]), on every
//!   replica, so a program applied straight to the deployment's database
//!   reaches the tenants within seconds and not at the next tick.
//! - **On the tick** (`ORDO_TENANT_CATCHUP_SECS`, default 15), for each space
//!   the register holds as behind, which is how a tenant that is asked for
//!   later finds its database moved. A sweep is repeated on the tick when
//!   the last one left a database it could not reach.
//!
//! The tick is not leader-only. Every replica runs it, because every replica
//! holds its own register and each must lift its own holds: one replica
//! brings the database forward under the apply lock and the others find it
//! already there, write nothing, and lift.
//!
//! # Seamless moves (increment 7, `plan-versions.md` §2.1)
//!
//! Since 2026-11-23 an activation no longer pins a tenant with a database of
//! its own to a version that database has not taken. The tenant keeps its
//! pin and serves its version, with a move open in `$moves`. The sweep
//! treats such a database as behind, brings it forward (the expand), and the
//! gate inside [`crate::schema_apply::bring_forward`] checks it holds the
//! new version. Only then is the pin switched
//! ([`crate::versions::Versions::finish_moves`]). A database that cannot be
//! reached leaves the move `waiting` and is swept again; a refusal by name
//! leaves it `refused`, the tenant serving its version, and the reason on
//! the move for the deployment owner. The hold-closed below remains for a
//! tenant already pinned to the serving version whose database is behind.
//!
//! # What it will not do
//!
//! It does not apply anything the deployment's own apply would refuse. A
//! refused change keeps the tenant closed with the refusal as its reason,
//! and is not asked again for the same version: asking a database the same
//! question every tick to hear the same refusal would fill its
//! `$migrations` with nothing. A new version, or a restart, asks again.
//!
//! It does not bring forward a database whose every tenant was deleted
//! (`std.space.delete`): the rows and keys are gone and nothing serves it.
//!
//! It does not delete a dropped field's column
//! ([`crate::schema_apply::bring_forward`] says why).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ordo_exec::spacedb::TargetVersion;

use crate::apply_op::ChangeLock;
use crate::schema_apply::{self as sa, Forward, Program};
use crate::spaces::Spaces;
use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};

/// The actor written into `$migrations` and the security stream for a
/// database the catch-up moved.
pub const ACTOR: &str = "platform:tenant-catch-up";
/// The op string beside it.
pub const OP: &str = "tenant.catch_up";

/// What the catch-up did for one space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caught {
    /// The database was brought to the serving version and the space lifted.
    Advanced,
    /// The database already records the serving version. The space was
    /// re-asked, so a replica that did not move it lifts its own hold.
    Current,
    /// The change was refused. The space stays closed with this reason, and
    /// is not asked again for this version.
    Refused(String),
    /// The database could not be asked or did not answer in time. Asked
    /// again on the next tick.
    Waiting(String),
    /// Another apply or attach holds the deployment, or the version moved
    /// while this waited. Asked again on the next tick.
    Busy,
    /// This node has no serving program to bring a database to.
    NoProgram,
    /// The tenant is pinned to this version, not the serving one, so its
    /// database is on its own version and left as it is (§1.3).
    Pinned(String),
}

/// What one sweep over the databases did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    pub advanced: usize,
    pub current: usize,
    /// `(target, reason)` for each database that was not brought forward.
    pub held: Vec<(String, String)>,
    /// A database could not be reached or asked. Another sweep may find it.
    pub transient: bool,
    /// Tenants whose move finished: their database took the serving
    /// version and their pin switched to it (`plan-versions.md` §2.1).
    pub moved: Vec<String>,
}

/// What one look at a database found.
enum Checked {
    /// It records another version than the serving one: bring it forward.
    Behind(ordo_exec::route::Target),
    /// It records the serving version, or none. Its label.
    Current(String),
    /// It records the version its own tenants are pinned to.
    OnPin,
}

/// The catch-up, one per node, shared by the worker and the deploy listener.
pub struct CatchUp {
    spaces: Arc<Spaces>,
    /// The deployment's own database: where the registry and the apply lock
    /// are.
    control: ordo_exec::Pool,
    /// The serving program, compiled once per version.
    program: Mutex<Option<Arc<Program>>>,
    /// Sweep on the next tick. Set at start, when the node swaps to a new
    /// version, and when a sweep left a database it could not reach.
    resweep: AtomicBool,
    /// One sweep at a time on this node.
    sweeping: tokio::sync::Mutex<()>,
    /// Databases being brought forward right now, and the most that were at
    /// once. The second is what the tests read to see the cap hold.
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    /// Where a finished sweep is reported, so `ordo apply` can wait for it
    /// (`$nodes`). Unset in tests and embeddings that run no door.
    status: std::sync::OnceLock<Arc<crate::node_status::NodeStatus>>,
    /// The deploy ops, for what a stored step runs its backfills with: the
    /// backfill functions and key custody (increment 11b). Unset, a step
    /// runs with the stored settings and refuses a function or a seal,
    /// naming why.
    apply: std::sync::OnceLock<Arc<crate::apply_op::DeploymentOps>>,
}

impl CatchUp {
    pub fn new(spaces: Arc<Spaces>, control: ordo_exec::Pool) -> Arc<CatchUp> {
        Arc::new(CatchUp {
            spaces,
            control,
            program: Mutex::new(None),
            resweep: AtomicBool::new(true),
            sweeping: tokio::sync::Mutex::new(()),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
            status: std::sync::OnceLock::new(),
            apply: std::sync::OnceLock::new(),
        })
    }

    /// Run stored steps with the deploy ops' backfill functions and key
    /// custody (increment 11b).
    pub fn steps_with(&self, apply: Arc<crate::apply_op::DeploymentOps>) {
        let _ = self.apply.set(apply);
    }

    /// What a stored step runs its backfills with on this node.
    async fn step_context(&self) -> crate::evolve::StepContext {
        if let Some(apply) = self.apply.get() {
            if let Ok(ctx) = apply.step_context().await {
                return ctx;
            }
        }
        crate::evolve::StepContext {
            settings: crate::backfill::stored_settings(&self.control)
                .await
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    /// **One database to `program`**: by its stored path when one leads
    /// there from the version it records (increment 11b: a seal, a fill or
    /// a rename runs as its stored step does, which the apply path
    /// refuses), by the apply path otherwise.
    async fn forward_target(
        &self,
        t: ordo_exec::route::Target,
        tenants: &[String],
        program: &Program,
        ctx: &crate::evolve::StepContext,
    ) -> sa::TenantApply {
        if let Ok(pool) = &t.pool {
            if let Some(outcome) = crate::every_tenant::forward_database(
                &self.control,
                pool,
                &t.label,
                tenants,
                program,
                ACTOR,
                ctx,
            )
            .await
            {
                let confirmed = match (&outcome, ordo_exec::spacedb::recorded_version(pool).await) {
                    (Ok(_), Ok(TargetVersion::At(v))) => Some(v),
                    _ => None,
                };
                return sa::TenantApply {
                    label: t.label,
                    outcome,
                    confirmed,
                };
            }
        }
        sa::forward_target(t, &self.control, program, ACTOR, OP).await
    }

    /// Report each finished sweep in this node's `$nodes` row.
    pub fn report_to(&self, status: Arc<crate::node_status::NodeStatus>) {
        let _ = self.status.set(status);
    }

    /// Ask for a sweep now: called when this node swaps to a new version and
    /// once at boot. Returns at once; the work is a spawned task.
    pub fn nudge(self: &Arc<Self>) {
        self.resweep.store(true, Ordering::SeqCst);
        let me = self.clone();
        tokio::spawn(async move {
            me.tick().await;
        });
    }

    /// The program this node is serving, compiled from the registry's active
    /// artifact, or `None` when there is none, it is not the version this
    /// node serves, or it does not compile.
    async fn serving_program(&self) -> Option<Arc<Program>> {
        let serving = self.spaces.deployment().current().version.clone();
        if serving.is_empty() || serving == "(none)" {
            return None;
        }
        if let Some(p) = self
            .program
            .lock()
            .expect("program cache is not poisoned")
            .as_ref()
            .filter(|p| p.version == serving)
        {
            return Some(p.clone());
        }
        let artifact = sa::deployed_artifact(&self.control).await?;
        if artifact.version != serving {
            return None;
        }
        // From the artifact and not from its source alone: a function's
        // code hash is in the stored document, and without it the build
        // differs and no tenant is ever brought forward.
        let program = match Program::from_artifact(&artifact) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                eprintln!("tenant catch-up: the serving program {serving} does not compile: {e}");
                return None;
            }
        };
        if !program.builds_as(&artifact) {
            eprintln!(
                "tenant catch-up: this Ordo release builds the serving version {serving} \
                 differently from the stored build, so no tenant database is brought forward"
            );
            return None;
        }
        *self.program.lock().expect("program cache is not poisoned") = Some(program.clone());
        Some(program)
    }

    /// Bring one space's database to the serving version, under the apply
    /// lock, then re-ask the resolver so the hold lifts.
    pub async fn forward_space(&self, space: &str) -> Caught {
        let Some(program) = self.serving_program().await else {
            return Caught::NoProgram;
        };
        let pool = match self.spaces.pool_of(space).await {
            Ok(p) => p,
            Err(e) => return Caught::Waiting(e.to_string()),
        };
        match ordo_exec::spacedb::recorded_version(&pool).await {
            Ok(TargetVersion::At(v)) if v == program.version => {
                self.spaces.reconcile(space).await;
                return Caught::Current;
            }
            Ok(TargetVersion::Unknown) => {
                self.spaces.reconcile(space).await;
                return Caught::Current;
            }
            Ok(_) => {}
            Err(e) => return Caught::Waiting(e.to_string()),
        }
        // The tenant's pin, read from the control database and not from
        // this node's copy, which may not yet hold a fresh tenant's pin.
        // A database on its own pin is not behind.
        // One on the serving version fences a node that has not read it.
        let pinned = match crate::versions::Versions::on(&self.control)
            .pin_of(space)
            .await
        {
            Ok(Some(crate::versions::Pin {
                version: Some(v), ..
            })) if v != program.version => {
                self.spaces.reconcile(space).await;
                return Caught::Pinned(v);
            }
            Ok(Some(crate::versions::Pin {
                version: Some(_), ..
            })) => vec![space.to_string()],
            Ok(_) => Vec::new(),
            Err(e) if e.is_missing_table() => Vec::new(),
            Err(e) => return Caught::Waiting(e.to_string()),
        };
        if let Some(why) = self.spaces.refused_at(space, &program.version) {
            return Caught::Refused(why);
        }
        let lock = match ChangeLock::take(&self.control).await {
            Ok(Some(l)) => l,
            Ok(None) => return Caught::Busy,
            Err(e) => return Caught::Waiting(format!("taking the apply lock: {e}")),
        };
        // An apply that landed while this waited for the lock changed what
        // is being served. What was compiled is no longer the target.
        if self.spaces.deployment().current().version != program.version {
            lock.release().await;
            return Caught::Busy;
        }
        let ctx = self.step_context().await;
        let out = match crate::every_tenant::forward_database(
            &self.control,
            &pool,
            space,
            &pinned,
            &program,
            ACTOR,
            &ctx,
        )
        .await
        {
            Some(by_path) => Ok(by_path),
            None => {
                tokio::time::timeout(
                    crate::evolve_settings::EvolveSettings::current().forward_timeout(),
                    sa::bring_forward_from(&pool, Some(&self.control), &program, ACTOR, OP),
                )
                .await
            }
        };
        lock.release().await;
        self.settle_forward(space, &program, out).await
    }

    /// What bringing `space` forward came to: the fleet view confirmed and
    /// the hold lifted when it moved, the refusal noted when it was refused.
    async fn settle_forward(
        &self,
        space: &str,
        program: &Program,
        out: Result<Result<Forward, sa::ForwardRefused>, tokio::time::error::Elapsed>,
    ) -> Caught {
        match out {
            Ok(Ok(forward)) => {
                self.confirm_in_fleet(space, &program.version).await;
                self.spaces.reconcile(space).await;
                match forward {
                    Forward::Advanced { statements } => {
                        println!(
                            "tenant catch-up: space {space} brought to {} ({statements} \
                             statement(s)) and served",
                            program.version
                        );
                        Caught::Advanced
                    }
                    Forward::Current => Caught::Current,
                }
            }
            Ok(Err(r)) if r.transient => Caught::Waiting(r.to_string()),
            Ok(Err(r)) => {
                let why = r.to_string();
                eprintln!(
                    "tenant catch-up: space {space} stays closed: bringing it to {} was \
                     refused: {why}",
                    program.version
                );
                self.spaces.note_refused(space, &program.version, &why);
                Caught::Refused(why)
            }
            Err(_) => Caught::Waiting(format!(
                "no answer within {}s (`{}`)",
                crate::evolve_settings::EvolveSettings::current().forward_timeout_secs,
                crate::evolve_settings::FORWARD_TIMEOUT_SETTING,
            )),
        }
    }

    /// The fleet view is a cache of what each database says (R-S2), so it is
    /// written from the database and never from this program's version, and
    /// a failure to write it is a log line.
    async fn confirm_in_fleet(&self, space: &str, _version: &str) {
        let id = ordo_crypto::SpaceId(space.to_string());
        let Ok(Some(attachment)) = ordo_exec::spacedb::lookup(&self.control, &id).await else {
            return;
        };
        let label =
            ordo_exec::route::target_label(&attachment.host, attachment.port, &attachment.db);
        let Ok(pool) = self.spaces.pool_of(space).await else {
            return;
        };
        let Ok(TargetVersion::At(v)) = ordo_exec::spacedb::recorded_version(&pool).await else {
            return;
        };
        if ordo_exec::fleet::ensure_table(&self.control).await.is_ok() {
            let at = ordo_exec::clock::now_secs() as i64;
            let _ = ordo_exec::fleet::confirm(&self.control, &label, &v, at).await;
        }
    }

    /// The most databases that were being brought forward at once, since
    /// this catch-up was made.
    pub fn peak_concurrent(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Ask one database what it records and bring it forward if it is
    /// behind. `Ok(None)` means it is already current.
    ///
    /// A database at the version its own tenant is pinned to (`pinned`,
    /// by database label) is on its own version and not behind
    /// (`plan-versions.md` §1.3): it is left as it is. A database at a
    /// version only some other tenant is pinned to is behind.
    async fn check_target(
        &self,
        target: ordo_exec::route::Target,
        program: &Program,
        pinned: &HashMap<String, HashSet<String>>,
        moving: &HashSet<String>,
    ) -> Result<Checked, (String, String)> {
        let pool = match &target.pool {
            Ok(p) => p.clone(),
            Err(why) => return Err((target.label.clone(), format!("unreachable: {why}"))),
        };
        match ordo_exec::spacedb::recorded_version(&pool).await {
            // A database with a tenant moving off its version is brought
            // forward even when another tenant there stays on it: the
            // change is additive, so the version it stays on still fits.
            Ok(TargetVersion::At(v))
                if !moving.contains(&target.label)
                    && pinned.get(&target.label).is_some_and(|p| p.contains(&v)) =>
            {
                Ok(Checked::OnPin)
            }
            Ok(TargetVersion::At(v)) if v != program.version => Ok(Checked::Behind(target)),
            Ok(_) => Ok(Checked::Current(target.label)),
            Err(e) => Err((target.label.clone(), format!("unreachable: {e}"))),
        }
    }

    /// **The end of each move this sweep decided** (`plan-versions.md`
    /// §2.1). A tenant whose database now holds the serving version is
    /// pinned to it, in one transaction with its `$pins` row, and this
    /// node takes the pin at once. A tenant whose database did not take it
    /// keeps its version, and its move says why: `waiting` when asking
    /// again may help (Q10, 2026-11-23), `refused` when the change was
    /// refused by name.
    async fn finish_moves(
        &self,
        version: &str,
        movers: &HashMap<String, Vec<String>>,
        done: &HashSet<String>,
        failed: &HashMap<String, (bool, String)>,
        out: &mut Swept,
    ) {
        let versions =
            crate::versions::Versions::on(&self.control).reaching(self.spaces.pools().as_ref());
        let at = ordo_exec::clock::now_secs();
        for (label, spaces) in movers {
            if done.contains(label) {
                match versions.finish_moves(spaces, version, ACTOR, at).await {
                    Ok(moved) => {
                        for space in &moved {
                            self.spaces.reload_pin(space).await;
                            println!("tenant catch-up: space {space} moved to {version}");
                        }
                        // One whose writes could not be held in time waits
                        // on its move, and the next tick asks again.
                        if moved.len() < spaces.len() {
                            out.transient |= versions.moves().await.is_ok_and(|open| {
                                open.iter().any(|m| {
                                    m.phase == crate::versions::MovePhase::Waiting
                                        && spaces.contains(&m.space)
                                })
                            });
                        }
                        out.moved.extend(moved);
                    }
                    Err(e) => {
                        out.transient = true;
                        eprintln!(
                            "tenant catch-up: the pins on {label} could not move to {version} \
                             ({e}); they stay where they are and are tried again"
                        );
                    }
                }
            } else if let Some((transient, why)) = failed.get(label) {
                let phase = if *transient {
                    crate::versions::MovePhase::Waiting
                } else {
                    crate::versions::MovePhase::Refused
                };
                for space in spaces {
                    if let Err(e) = versions.note_move(space, version, phase, why).await {
                        eprintln!("tenant catch-up: the move of {space} was not noted ({e})");
                    }
                    if !*transient {
                        eprintln!(
                            "tenant catch-up: space {space} stays on its version and keeps \
                             serving it: moving to {version} was refused: {why}"
                        );
                    }
                }
            }
        }
    }

    /// One pass over every database the resolver lists, bringing each that
    /// records another version to the serving one.
    ///
    /// Several databases move at once, as many as the tenant dial cap
    /// ([`ordo_exec::route::PoolResolver::walk_concurrency`]) allows, in
    /// batches of that size. Each batch takes the apply lock once and holds
    /// it for the batch only, so an apply or an attach in between waits for
    /// one batch and not for the whole fleet. Each database is bounded, and
    /// one that fails is held and reported while the rest go on.
    pub async fn sweep(&self) -> Swept {
        let _one = self.sweeping.lock().await;
        let started = std::time::Instant::now();
        let mut out = Swept::default();
        self.close_due_soaks().await;
        let Some(program) = self.serving_program().await else {
            return out;
        };
        let Some(fleet) = self.read_fleet(&mut out).await else {
            return out;
        };
        let Fleet {
            targets,
            cap,
            occupants,
            deleted,
        } = fleet;
        let erased = erased_labels(&occupants, &deleted);
        let OpenMoves { moves, dual } = self.open_moves(&program, &mut out).await;
        let movers = movers_by_database(&occupants, &moves, &mut out);
        let mut by_label: HashMap<String, Vec<String>> = HashMap::new();
        for (space, a) in &occupants {
            by_label
                .entry(ordo_exec::route::target_label(&a.host, a.port, &a.db))
                .or_default()
                .push(space.0.clone());
        }
        let pinned = self.pinned_versions(occupants, &moves, &dual, &program);
        let targets: Vec<_> = targets
            .into_iter()
            .filter(|t| t.label != ordo_exec::route::DEFAULT_LABEL)
            .filter(|t| !erased.contains(&t.label))
            .collect();
        let moving_labels: HashSet<String> = movers.keys().cloned().collect();
        let plan = SweepPlan {
            program: &program,
            pinned,
            moving_labels,
            movers,
            occupants: by_label,
        };
        // Databases that hold the serving version after this sweep, and
        // those that did not take it, with whether asking again may help.
        let mut tally = Tally::default();
        let mut rest = targets.into_iter().peekable();
        while rest.peek().is_some() {
            let batch: Vec<_> = rest.by_ref().take(cap).collect();
            if self.sweep_batch(batch, &plan, &mut out, &mut tally).await == Batch::VersionMoved {
                return out;
            }
        }
        let Tally { done, failed } = tally;
        self.finish_moves(&program.version, &plan.movers, &done, &failed, &mut out)
            .await;
        self.lift_holds().await;
        log_sweep(&program, &out);
        self.report_swept(&program, &out, started).await;
        out
    }

    /// Soaks whose time has passed close on this tick (increment 11a).
    /// A function fill's catch-up runs with this node's functions.
    async fn close_due_soaks(&self) {
        let ctx = self.step_context().await;
        crate::dual_writes::close_due_with(
            &crate::dual_writes::MoveContext {
                control: &self.control,
                pools: self.spaces.pools().as_ref(),
                spaces: Some(self.spaces.as_ref()),
            },
            Some(&ctx),
        )
        .await;
    }

    /// The databases the resolver lists, how many may move at once, which
    /// tenant each database holds and which tenants were deleted. `None`,
    /// with the sweep marked transient, when one could not be read.
    async fn read_fleet(&self, out: &mut Swept) -> Option<Fleet> {
        let targets = match self.spaces.pools().targets().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("tenant catch-up: the databases could not be listed ({e})");
                out.transient = true;
                return None;
            }
        };
        let cap = self.spaces.pools().walk_concurrency().max(1);
        // Each database's own tenants' pins, besides the serving version:
        // a database at one of them is on its pin, not behind. A tenant
        // this node holds no pin for yet counts as pinned to
        // `versions.new_tenant`, so a fresh tenant is not moved off it.
        let occupants = match ordo_exec::spacedb::all(&self.control).await {
            Ok(a) => a,
            Err(e) if e.is_missing_table() => vec![],
            Err(e) => {
                eprintln!("tenant catch-up: the tenant databases could not be read ({e})");
                out.transient = true;
                return None;
            }
        };
        // **A database whose every tenant was deleted is left where it is.**
        // `std.space.delete` erased its rows and destroyed its keys, and
        // keeps the database; nothing serves it again. Bringing it forward
        // would write to a tenant that is gone, and a step that needs its
        // keys would hold it, and the sweep, on every tick.
        let deleted = match crate::tenants::deleted_ids(&self.control).await {
            Ok(d) => d,
            Err(e) => {
                eprintln!("tenant catch-up: the deleted tenants could not be read ({e})");
                out.transient = true;
                return None;
            }
        };
        Some(Fleet {
            targets,
            cap,
            occupants,
            deleted,
        })
    }

    /// **Open moves to the serving version** (`plan-versions.md` §2.1):
    /// a tenant still on its old version while its database is brought
    /// forward. Its database counts as behind, not as on its pin. A move
    /// refused by name is not tried again for this version, and is said.
    /// A move with dual writes (increment 11a) is its own: its database
    /// holds both its versions, and only its own commands move it.
    async fn open_moves(&self, program: &Program, out: &mut Swept) -> OpenMoves {
        let (moves, dual): (
            HashMap<String, crate::versions::Move>,
            HashMap<String, crate::versions::Move>,
        ) = match crate::versions::Versions::on(&self.control).moves().await {
            Ok(m) => {
                let (dual, rest): (Vec<_>, Vec<_>) = m.into_iter().partition(|m| m.is_dual());
                (
                    rest.into_iter()
                        .filter(|m| m.to == program.version)
                        .map(|m| (m.space.clone(), m))
                        .collect(),
                    dual.into_iter().map(|m| (m.space.clone(), m)).collect(),
                )
            }
            Err(e) => {
                eprintln!("tenant catch-up: the open moves could not be read ({e})");
                out.transient = true;
                (HashMap::new(), HashMap::new())
            }
        };
        OpenMoves { moves, dual }
    }

    /// Each database's own tenants' versions other than the serving one,
    /// by database label: a database at one of them is on its pin, not
    /// behind. A tenant moving to the serving version counts for none; a
    /// tenant with dual writes counts for both its versions.
    fn pinned_versions(
        &self,
        occupants: Occupants,
        moves: &HashMap<String, crate::versions::Move>,
        dual: &HashMap<String, crate::versions::Move>,
        program: &Program,
    ) -> HashMap<String, HashSet<String>> {
        let moving = |space: &str| {
            moves
                .get(space)
                .is_some_and(|m| m.phase != crate::versions::MovePhase::Refused)
        };
        let d = self.spaces.deployment();
        let pins = d.pins().by_space;
        let fresh = d.new_tenant();
        let mut m: HashMap<String, HashSet<String>> = HashMap::new();
        for (space, a) in occupants {
            if moving(&space.0) {
                continue;
            }
            if let Some(mv) = dual.get(&space.0) {
                let label = ordo_exec::route::target_label(&a.host, a.port, &a.db);
                for v in [&mv.from, &mv.to] {
                    if *v != program.version {
                        m.entry(label.clone()).or_default().insert(v.clone());
                    }
                }
                continue;
            }
            let v = match pins.get(&space.0) {
                Some((v, _)) => Some(v.clone()),
                None => fresh.clone(),
            };
            if let Some(v) = v.filter(|v| *v != program.version) {
                m.entry(ordo_exec::route::target_label(&a.host, a.port, &a.db))
                    .or_default()
                    .insert(v);
            }
        }
        m
    }

    /// One batch of databases: each asked what it records, then those
    /// behind brought forward together under the apply lock, which is held
    /// for the batch only. A database that fails is held and reported while
    /// the rest go on.
    async fn sweep_batch(
        &self,
        batch: Vec<Target>,
        plan: &SweepPlan<'_>,
        out: &mut Swept,
        tally: &mut Tally,
    ) -> Batch {
        let program = plan.program;
        let behind = self.check_batch(batch, plan, out, tally).await;
        if behind.is_empty() {
            return Batch::Next;
        }
        let lock = match ChangeLock::take(&self.control).await {
            Ok(Some(l)) => l,
            Ok(None) => {
                out.transient = true;
                for t in behind {
                    out.held
                        .push((t.label, "an apply holds the deployment".into()));
                }
                return Batch::Next;
            }
            Err(e) => {
                out.transient = true;
                for t in behind {
                    out.held
                        .push((t.label, format!("taking the apply lock: {e}")));
                }
                return Batch::Next;
            }
        };
        if self.spaces.deployment().current().version != program.version {
            // The version moved: the swap that moved it asks for its own
            // sweep.
            lock.release().await;
            out.transient = true;
            return Batch::VersionMoved;
        }
        let forwarded = self.forward_batch(behind, plan).await;
        lock.release().await;
        tally_forwarded(forwarded, out, tally);
        Batch::Next
    }

    /// Ask each database in the batch what it records, at once. Those
    /// behind are returned; the rest are counted.
    async fn check_batch(
        &self,
        batch: Vec<Target>,
        plan: &SweepPlan<'_>,
        out: &mut Swept,
        tally: &mut Tally,
    ) -> Vec<Target> {
        let SweepPlan {
            program,
            pinned,
            moving_labels,
            ..
        } = plan;
        let Tally { done, failed } = tally;
        let checks = futures::future::join_all(
            batch
                .into_iter()
                .map(|t| self.check_target(t, program, pinned, moving_labels)),
        )
        .await;
        let mut behind = Vec::new();
        for c in checks {
            match c {
                Ok(Checked::Behind(t)) => behind.push(t),
                Ok(Checked::Current(label)) => {
                    out.current += 1;
                    done.insert(label);
                }
                Ok(Checked::OnPin) => out.current += 1,
                Err(held) => {
                    out.transient = true;
                    failed.insert(held.0.clone(), (true, held.1.clone()));
                    out.held.push(held);
                }
            }
        }
        behind
    }

    /// Bring the batch's databases that are behind forward at once, under
    /// the lock the caller holds, counting how many are in flight.
    async fn forward_batch(
        &self,
        behind: Vec<Target>,
        plan: &SweepPlan<'_>,
    ) -> Vec<sa::TenantApply> {
        let SweepPlan {
            program,
            movers,
            occupants,
            ..
        } = plan;
        let ctx = self.step_context().await;
        futures::future::join_all(behind.into_iter().map(|t| async {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let tenants = match movers.get(&t.label) {
                Some(moving) => moving.clone(),
                None => {
                    self.pinned_to(&program.version, occupants.get(&t.label))
                        .await
                }
            };
            let d = self.forward_target(t, &tenants, program, &ctx).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            d
        }))
        .await
    }

    /// Which of a database's tenants are pinned to `version` already, read
    /// under the lock the caller holds. A pin that is not read is said, and
    /// its tenant is brought forward with no fence.
    async fn pinned_to(&self, version: &str, tenants: Option<&Vec<String>>) -> Vec<String> {
        let versions = crate::versions::Versions::on(&self.control);
        let mut out = Vec::new();
        for space in tenants.into_iter().flatten() {
            match versions.pin_of(space).await {
                Ok(Some(p)) if p.version.as_deref() == Some(version) => out.push(space.clone()),
                Ok(_) => {}
                Err(e) if e.is_missing_table() => {}
                Err(e) => eprintln!("tenant catch-up: the pin of {space} was not read ({e})"),
            }
        }
        out
    }

    /// Every hold this node keeps for a database that is now current is
    /// asked again, which lifts it.
    async fn lift_holds(&self) {
        for space in self.spaces.awaiting_schema() {
            self.spaces.reconcile(&space).await;
        }
    }

    /// Said in `$nodes`, which is what `ordo apply` waits on. Only when
    /// the version swept is still the one served: a sweep for a version
    /// this node has moved past says nothing about the new one.
    async fn report_swept(&self, program: &Program, out: &Swept, started: std::time::Instant) {
        if let Some(status) = self.status.get() {
            if self.spaces.deployment().current().version == program.version {
                status
                    .swept(
                        &program.version,
                        out.held.clone(),
                        out.transient,
                        started.elapsed().as_millis() as u64,
                    )
                    .await;
            }
        }
    }

    /// One tick: a sweep when one is due, then each space this node holds
    /// closed for a database that is behind. Returns how many it moved.
    pub async fn tick(&self) -> u64 {
        let mut moved = 0;
        if self.resweep.swap(false, Ordering::SeqCst) {
            let swept = self.sweep().await;
            moved += (swept.advanced + swept.moved.len()) as u64;
            if swept.transient {
                self.resweep.store(true, Ordering::SeqCst);
            }
        }
        for space in self.spaces.awaiting_schema() {
            if self.forward_space(&space).await == Caught::Advanced {
                moved += 1;
            }
        }
        moved
    }
}

type Target = ordo_exec::route::Target;

/// Each tenant database and the tenant it holds, as the control database
/// records them.
type Occupants = Vec<(
    ordo_crypto::custody::SpaceId,
    ordo_exec::spacedb::DbAttachment,
)>;

/// What a sweep reads before it asks any database.
struct Fleet {
    /// The databases the resolver lists.
    targets: Vec<Target>,
    /// How many are brought forward at once.
    cap: usize,
    occupants: Occupants,
    /// The tenants `std.space.delete` ended.
    deleted: HashSet<String>,
}

/// The open moves a sweep reads: to the serving version, by space, and
/// those with dual writes, by space.
struct OpenMoves {
    moves: HashMap<String, crate::versions::Move>,
    dual: HashMap<String, crate::versions::Move>,
}

/// What every batch of one sweep is decided against.
struct SweepPlan<'a> {
    program: &'a Program,
    /// Each database's own tenants' versions other than the serving one.
    pinned: HashMap<String, HashSet<String>>,
    /// The databases with a tenant moving to the serving version.
    moving_labels: HashSet<String>,
    /// Those tenants, by database label.
    movers: HashMap<String, Vec<String>>,
    /// Every tenant, by database label.
    occupants: HashMap<String, Vec<String>>,
}

/// What a sweep's batches found, for the moves it decided.
#[derive(Default)]
struct Tally {
    /// Databases that hold the serving version after this sweep.
    done: HashSet<String>,
    /// Those that did not take it, with whether asking again may help.
    failed: HashMap<String, (bool, String)>,
}

/// How one batch ended.
#[derive(Debug, PartialEq, Eq)]
enum Batch {
    /// Go on to the next batch.
    Next,
    /// The served version moved while the batch waited for the lock: the
    /// sweep stops, and the swap that moved it asks for its own.
    VersionMoved,
}

/// The labels of the databases whose every tenant was deleted.
fn erased_labels(occupants: &Occupants, deleted: &HashSet<String>) -> HashSet<String> {
    let mut live: HashSet<String> = HashSet::new();
    let mut all: HashSet<String> = HashSet::new();
    for (space, a) in occupants {
        let label = ordo_exec::route::target_label(&a.host, a.port, &a.db);
        if !deleted.contains(&space.0) {
            live.insert(label.clone());
        }
        all.insert(label);
    }
    all.difference(&live).cloned().collect()
}

/// The tenants moving to the serving version, by database label. A move
/// refused by name is held and said instead.
fn movers_by_database(
    occupants: &Occupants,
    moves: &HashMap<String, crate::versions::Move>,
    out: &mut Swept,
) -> HashMap<String, Vec<String>> {
    let mut movers: HashMap<String, Vec<String>> = HashMap::new();
    for (space, a) in occupants {
        let Some(m) = moves.get(&space.0) else {
            continue;
        };
        if m.phase == crate::versions::MovePhase::Refused {
            out.held.push((space.0.clone(), m.line()));
            continue;
        }
        movers
            .entry(ordo_exec::route::target_label(&a.host, a.port, &a.db))
            .or_default()
            .push(space.0.clone());
    }
    movers
}

/// Each database brought forward, or held, into the sweep's counts.
fn tally_forwarded(forwarded: Vec<sa::TenantApply>, out: &mut Swept, tally: &mut Tally) {
    let Tally { done, failed } = tally;
    for d in forwarded {
        match d.outcome {
            Ok(Forward::Advanced { .. }) => {
                out.advanced += 1;
                done.insert(d.label);
            }
            Ok(Forward::Current) => {
                out.current += 1;
                done.insert(d.label);
            }
            Err(r) => {
                out.transient |= r.transient;
                failed.insert(d.label.clone(), (r.transient, r.to_string()));
                out.held.push((d.label, r.to_string()));
            }
        }
    }
}

/// The sweep's summary line, when it moved or held anything, and a line
/// for each database held.
fn log_sweep(program: &Program, out: &Swept) {
    if out.advanced > 0 || !out.held.is_empty() {
        println!(
            "tenant catch-up: {} database(s) brought to {}, {} already there, {} held",
            out.advanced,
            program.version,
            out.current,
            out.held.len()
        );
    }
    for (target, why) in &out.held {
        eprintln!("tenant catch-up: {target} not brought forward: {why}");
    }
}

/// The catch-up as a supervised worker.
pub struct TenantCatchUp {
    pub catchup: Arc<CatchUp>,
    /// `ORDO_TENANT_CATCHUP_SECS`, default 15.
    pub every: Duration,
}

impl TenantCatchUp {
    /// `ORDO_TENANT_CATCHUP_SECS`, checked at boot.
    pub fn period_from_env() -> Duration {
        crate::settings_declared::TENANT_CATCHUP.checked_duration()
    }
}

impl Worker for TenantCatchUp {
    fn name(&self) -> &'static str {
        "tenant.catchup"
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn run<'a>(&'a self, _ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let moved = self.catchup.tick().await;
            Ok(if moved == 0 {
                Progress::idle()
            } else {
                Progress::did(moved)
            })
        })
    }
}
