//! What a step runs its backfills with.
//!
//! Moved out of `crate::evolve` (2026-12-05) so `crate::deployment_ops`
//! builds one without naming `evolve`, which names `deployment_ops` back.
//! `crate::evolve` re-exports it, so callers keep their paths.

/// What a step runs its backfills with (10b).
#[derive(Clone, Default)]
pub struct StepContext {
    pub settings: crate::backfill::BackfillSettings,
    /// Runs backfill functions (B6). `None` refuses a function fill.
    pub functions: Option<std::sync::Arc<dyn crate::backfill::BackfillFunctions>>,
    /// Key custody, for a step that seals a field (increment 13). `None`
    /// refuses the seal, naming why.
    pub keys: Option<std::sync::Arc<dyn ordo_crypto::KeyProvider>>,
    /// The tenant and the pin epoch it will be pinned under once the step
    /// ends (`ordo evolve --tenant`). A seal's end raises the tenant's pin
    /// fence to it in the transaction that drops the plaintext, so a node
    /// still on the version before writes nothing more there until it
    /// reads the new pin (increment 13 under live writes).
    pub fence: Option<(String, i64)>,
    /// The other tenants on the same database, each with the pin epoch it
    /// is moved under next: a seal on a database several tenants share
    /// raises every one's fence in the end's transaction (increment 11b
    /// part 2).
    pub fences: Vec<(String, i64)>,
    /// The command logs an `acl` step has read, kept from one walk to the
    /// next, so the walk with writes held reads only what is new.
    pub creators: crate::backfill::CreatorLogs,
}

impl StepContext {
    /// [`StepContext::fence`] and [`StepContext::fences`], together.
    pub(crate) fn all_fences(&self) -> Vec<(String, i64)> {
        self.fence
            .iter()
            .chain(self.fences.iter())
            .cloned()
            .collect()
    }
}
