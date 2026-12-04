//! **The context every deployment op is given** (`DeploymentOps`): an
//! apply, an activation, a stored step, a move, a rollout, a window. It
//! holds no behaviour of the apply itself; `apply_op` is a layer above
//! (`docs/plan-host-split.md`, "Where this stands", item 1).

use std::sync::Arc;

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::clock::now_secs;
use ordo_exec::Pool;

/// The version hash platform ops carry.
///
/// Not a content hash of anything, because there is no artifact to hash: a
/// platform op's behaviour is this binary's, not a deployed program's. The
/// word is deliberately not a version *number* — a caller comparing two
/// deployments' `callersOf` is comparing binaries, and a fake semver would
/// invite them to think otherwise.
pub const PLATFORM_VERSION: &str = "platform";

/// **This node, as it serves tenants**: the live state a move, a rollback
/// or a prune touches so this node takes a change at once rather than on
/// the pin stream's next read. The host's resolver implements it.
pub trait ServingNode: Send + Sync {
    /// Whether this node serves `space` now: a version is loaded for its pin.
    fn serves(&self, space: &str) -> bool;
    /// Take one pin change for `space`. An epoch no newer than the one held
    /// is ignored.
    fn note_pin(&self, space: &str, version: &str, epoch: i64, seq: i64);
    /// Forget what this node learned of every tenant's database shape.
    fn forget_shapes(&self);
    /// Read `space`'s pin from the control database again and take it.
    fn reload_pin<'a>(&'a self, space: &'a str) -> futures::future::BoxFuture<'a, ()>;
}

/// **What every deployment op is given**: the deployment's own database,
/// every database it serves from, its own space, its security record,
/// and what the runtime sets once built. It was `DeploymentOps` in `apply_op`.
///
/// `Option` on [`crate::platform_ops::PlatformOps`], on the terms its
/// module doc sets for every other wired surface: a deployment either hands
/// this over **and** registers the spec, or hands over neither.
pub struct DeploymentOps {
    /// The control database: where `$artifacts`, `$activations` and
    /// `$migrations` are. The registry is about the deployment rather than
    /// about any one space, so it does not move when a space does — and a
    /// schema is the deployment's for the same reason.
    pub pool: Pool,
    /// **Every database this deployment serves from** (18d T7 R-S3).
    ///
    /// The apply walks this rather than applying to [`Self::pool`] alone,
    /// because `$artifacts` and `$activations` are deployment-wide: a
    /// program activated while one target is behind is a program whose
    /// tables that tenant's database does not have, and every request in
    /// that tenant then fails per statement, late, and differently each
    /// time. The walk is `schema_apply::apply_everywhere`; this is the
    /// same resolver `Spaces` holds, handed in rather than built here for
    /// T2's reason.
    pub pools: Arc<dyn ordo_exec::route::PoolResolver>,
    /// The deployment's own space: `RuntimeConfig::space`, the one the
    /// binary was configured with. Check 3 of the gate compares the bound
    /// space against this; see the module doc for why it is a name and not
    /// `is_system_space`.
    pub home: String,
    /// The deployment's security record. Each change through the door
    /// (an apply, an activation) is written to it as a `deploy` event
    /// (`plan-console.md` G12). `None` records nothing there; the registry
    /// rows still name the caller.
    pub stream: Option<Arc<ordo_secevent::Recorder>>,
    /// Runs backfill functions (10b, B6): this node's backend functions,
    /// set by the runtime once they are built. Unset, a step that fills a
    /// field with a function is refused naming why.
    pub backfill_functions: std::sync::OnceLock<Arc<dyn crate::backfill::BackfillFunctions>>,
    /// This node's resolver, set by the runtime: a move with dual writes
    /// (increment 11a) has this node take each pin and overlay change at
    /// once, rather than on the pin stream's next read. Unset, the stream
    /// takes them.
    pub spaces: std::sync::OnceLock<Arc<dyn ServingNode>>,
    /// Key custody for a step that seals a field (increment 13), set by the
    /// runtime. Unset, such a step is refused naming why.
    pub backfill_keys: std::sync::OnceLock<Arc<dyn ordo_crypto::KeyProvider>>,
    /// The client to other deployments' doors (step G4), set by the
    /// runtime: a program's `peer` blocks are checked against each holder
    /// with it. Unset, a program with a `peer` block is refused naming the
    /// settings.
    ///
    /// Carried, never read here: the client is the host's, a layer above.
    /// The host puts it in and takes it out by its type
    /// (`ordo_host::peer_client::{give, of}`).
    pub peer_client: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
}

impl DeploymentOps {
    pub fn new(
        pool: Pool,
        pools: Arc<dyn ordo_exec::route::PoolResolver>,
        home: &str,
    ) -> Arc<DeploymentOps> {
        Self::recording(pool, pools, home, None)
    }

    /// [`DeploymentOps::new`], writing each change to `stream`.
    pub fn recording(
        pool: Pool,
        pools: Arc<dyn ordo_exec::route::PoolResolver>,
        home: &str,
        stream: Option<Arc<ordo_secevent::Recorder>>,
    ) -> Arc<DeploymentOps> {
        Arc::new(DeploymentOps {
            pool,
            pools,
            home: home.to_string(),
            stream,
            backfill_functions: std::sync::OnceLock::new(),
            spaces: std::sync::OnceLock::new(),
            backfill_keys: std::sync::OnceLock::new(),
            peer_client: std::sync::OnceLock::new(),
        })
    }

    /// What a stored step runs its backfills with (10b): the backfill
    /// settings as stored in `$version_settings` (Q15; unset ones are the
    /// plan's defaults), and this node's backend functions when the runtime
    /// gave them ([`DeploymentOps::backfill_functions`]).
    pub async fn step_context(&self) -> Result<crate::evolve::StepContext, ExecError> {
        let settings = crate::backfill::stored_settings(&self.pool)
            .await
            .map_err(|e| {
                e.to_exec_error("the step was not run: the backfill settings could not be read")
            })?;
        Ok(crate::evolve::StepContext {
            settings,
            functions: self.backfill_functions.get().cloned(),
            keys: self.backfill_keys.get().cloned(),
            fence: None,
            fences: Vec::new(),
        })
    }

    /// Check 3 of the gate (see the module doc), for every deploy op.
    ///
    /// **`not_found`, and not `access_denied`**, for two reasons that
    /// agree. The mechanical one: `access_denied` is the *door's* word and
    /// an executor that said it would reach the caller as `internal`. The
    /// honest one: these ops do not exist in that space. No membership
    /// change in a tenant space will ever make the call succeed, which is
    /// what separates "there is nothing here" from "not for you".
    pub fn home_only(&self, space: &str) -> Result<(), ExecError> {
        if space != self.home {
            return Err(ExecError::new(
                ErrorCode::NotFound,
                "the deployment's program is the deployment's rather than a space's: this op \
                 answers only when it is bound to the deployment's own space, and owning a \
                 space you were given is not owning the deployment that serves it",
            ));
        }
        Ok(())
    }

    /// Write one deploy act to the security record, when there is one.
    pub fn record(&self, by: &str, op: &str, act: &str, detail: String) {
        let Some(stream) = &self.stream else {
            return;
        };
        stream.observe(
            ordo_secevent::Observation {
                space: None,
                subject: ordo_secevent::Subject::member(by),
                op: op.to_string(),
                kind: ordo_secevent::EventKind::Deploy {
                    act: act.to_string(),
                    detail,
                },
                at: ordo_commandlog::Timestamp(now_secs()),
                correlation: ordo_secevent::correlation::mint(),
            },
            ordo_secevent::Relationship::None,
        );
    }
}
