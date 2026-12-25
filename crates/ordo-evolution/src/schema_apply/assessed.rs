use ordo_exec::migrate;
use ordo_schema::diff::Change;

// ── the plan, as data ───────────────────────────────────────────────────

/// A probe's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The change has no probe.
    None,
    /// Clean, and what was asked.
    Clean(String),
    /// Non-empty: what was asked, and the offending values.
    Dirty { what: String, lines: Vec<String> },
}

/// One change with its probe and its rulings.
#[derive(Debug, Clone)]
pub struct Assessed {
    pub change: Change,
    /// Refusal classes raised against this change: a ruling
    /// (`unseal_refused`), a deploy-order violation
    /// (`drop_read_by_active_op`), or the probe's own (`probe_not_empty`,
    /// `probe_unavailable — <why>`).
    pub refused: Vec<String>,
    /// §5 D3: the serving artifact's ops that still name what this drops.
    pub readers: Vec<String>,
    /// The probe's answer. A database that could not be asked keeps its
    /// fault whole, so a busy pool stays busy in the plan (AGENTS.md rule 9).
    pub probe: Option<Result<Probe, ordo_fault::StoreFault>>,
    /// Class B's freeze-estimate inputs: the entity's extent and the
    /// measured scan rate.
    pub extent: Option<(migrate::Extent, Option<f64>)>,
}
