//! **A stored plan, as `$plans` holds it**, and the read of them all. A
//! leaf: `crate::evolve` writes them, and what only reads one names nothing
//! above it.

use ordo_exec::{Pool, PoolError};
use serde_json::{json, Value};

/// One stored plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlan {
    pub seq: i64,
    pub from: String,
    pub to: String,
    pub digest: String,
    pub options: String,
    /// The receipt, canonical JSON.
    pub receipt: String,
    pub actor: String,
    pub at: u64,
}

impl StoredPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "seq": self.seq, "from": self.from, "to": self.to, "digest": self.digest,
            "options": self.options, "actor": self.actor, "at": self.at,
            "receipt": serde_json::from_str::<Value>(&self.receipt).unwrap_or(Value::Null),
        })
    }

    pub fn from_json(v: &Value) -> Option<StoredPlan> {
        Some(StoredPlan {
            seq: v["seq"].as_i64()?,
            from: v["from"].as_str()?.to_string(),
            to: v["to"].as_str()?.to_string(),
            digest: v["digest"].as_str()?.to_string(),
            options: v["options"].as_str().unwrap_or_default().to_string(),
            receipt: if v["receipt"].is_null() {
                String::new()
            } else {
                ordo_plan::artifact::to_bytes(&v["receipt"])
            },
            actor: v["actor"].as_str().unwrap_or_default().to_string(),
            at: v["at"].as_u64().unwrap_or(0),
        })
    }
}

pub(crate) const PLAN_COLUMNS: &str =
    "\"seq\", \"from_version\", \"to_version\", \"digest\", \"options\", \"receipt\", \"actor\", \"at\"";

pub(crate) fn plan_row(r: &[Option<String>]) -> Option<StoredPlan> {
    let g = |i: usize| r.get(i).cloned().flatten();
    Some(StoredPlan {
        seq: g(0)?.parse().ok()?,
        from: g(1)?,
        to: g(2)?,
        digest: g(3)?,
        options: g(4).unwrap_or_default(),
        receipt: g(5).unwrap_or_default(),
        actor: g(6).unwrap_or_default(),
        at: g(7).and_then(|s| s.parse().ok()).unwrap_or(0),
    })
}

/// Every stored plan, oldest first. A database with no `$plans` has none.
pub(crate) async fn all(pool: &Pool) -> Result<Vec<StoredPlan>, PoolError> {
    match pool
        .rows(&format!(
            "SELECT {PLAN_COLUMNS} FROM \"$plans\" ORDER BY \"seq\""
        ))
        .await
    {
        Ok(rows) => Ok(rows.iter().filter_map(|r| plan_row(r)).collect()),
        Err(e) if e.is_missing_table() => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}
