use ordo_exec::migrate;
use ordo_schema::diff::Change;
use serde_json::{json, Value};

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

/// The write freeze a class B change is estimated to take on one database
/// ([`migrate::freeze_estimate`]), as a plan reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freeze {
    pub spaces: i64,
    pub rows: i64,
    pub estimate: String,
}

impl Freeze {
    /// `None` for a change that was not measured: every class but B.
    pub fn of(assessed: &Assessed) -> Option<Freeze> {
        assessed.extent.map(|(extent, rate)| Freeze {
            spaces: extent.spaces,
            rows: extent.rows,
            estimate: migrate::freeze_estimate(extent.rows, rate),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({ "estimate": self.estimate, "spaces": self.spaces, "rows": self.rows })
    }
}
