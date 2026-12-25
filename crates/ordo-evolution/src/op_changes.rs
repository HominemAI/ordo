//! **The ops and routines a version removes and adds**, as the plan lists
//! them (owner, 2026-12-22: an op the app developer renames with no `prev`
//! mark cannot be known to be a rename; "those changes would be called out
//! during plan along with any other change and can be spotted at that
//! time").
//!
//! [`ordo_schema::diff::Change`] is the schema's diff and stays so: every
//! change in it is about an entity, is classed A to D, and is stored in a
//! plan's receipt. An op is not an entity, and its removal refuses
//! nothing by itself, so op changes are listed here, beside the schema's:
//!
//! - an op or a routine the old version has and the new one does not:
//!   removed. With it, the live guest shares (`shr_` grants) and the live
//!   approvals for agents and integrations (every other grant) that name
//!   it, counted per space, never their rows;
//! - one the new version has and the old one does not: added;
//! - a derived op whose name moved with an entity's `prev` rename
//!   (`std.<entity>.<verb>`, the `acl` link's `grant`, `revoke` and
//!   `set...Level`, [`ordo_schema::prev::NameMap::op`]): renamed, not
//!   removed and added. A share and an approval follow it
//!   (`crate::grant_names`). An approval whose renamed op reaches more is
//!   not counted here: that needs both versions' op pins, which this list
//!   does not read.
//!
//! Hand-written and derived ops alike: both are in the artifact's `ops`.
//! Routines are named by the app developer as ops are, and are listed the
//! same way. Op changes stay outside a stored plan's digest, as its
//! readers and warnings do: a plan stored before they were listed renders
//! to the digest it was stored with.

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::{sql_lit, Pool};
use ordo_identity::grants::SHARE_GRANT_PREFIX;
use ordo_schema::prev::NameMap;
use ordo_schema::Schema;
use serde_json::{json, Value};

/// One op or routine the new version removes, adds or renames.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OpChange {
    Removed {
        op: String,
    },
    Added {
        op: String,
    },
    /// A derived op whose name moved through a `prev` rename.
    Renamed {
        from: String,
        op: String,
    },
    RoutineRemoved {
        routine: String,
    },
    RoutineAdded {
        routine: String,
    },
}

impl OpChange {
    /// `removed`, `added`, `renamed`: the word the wire carries.
    pub fn kind(&self) -> &'static str {
        match self {
            OpChange::Removed { .. } | OpChange::RoutineRemoved { .. } => "removed",
            OpChange::Added { .. } | OpChange::RoutineAdded { .. } => "added",
            OpChange::Renamed { .. } => "renamed",
        }
    }

    /// The op's or routine's name in the new version, or in the old one
    /// when it is removed.
    pub fn name(&self) -> &str {
        match self {
            OpChange::Removed { op } | OpChange::Added { op } | OpChange::Renamed { op, .. } => op,
            OpChange::RoutineRemoved { routine } | OpChange::RoutineAdded { routine } => routine,
        }
    }

    fn is_routine(&self) -> bool {
        matches!(
            self,
            OpChange::RoutineRemoved { .. } | OpChange::RoutineAdded { .. }
        )
    }
}

impl std::fmt::Display for OpChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpChange::Removed { op } => write!(
                f,
                "op `{op}` removed: a call to it is refused once this version serves"
            ),
            OpChange::Added { op } => write!(f, "op `{op}` added"),
            OpChange::Renamed { from, op } => write!(
                f,
                "op `{from}` is renamed to `{op}` with its entity's `prev` rename; shares \
                 and approvals naming it follow unless the op now reaches more"
            ),
            OpChange::RoutineRemoved { routine } => write!(
                f,
                "routine `{routine}` removed: it stops running once this version serves"
            ),
            OpChange::RoutineAdded { routine } => write!(f, "routine `{routine}` added"),
        }
    }
}

/// The live grants in one space that name a removed op: guest shares, and
/// approvals a person gave an agent or an integration (every other grant).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharesNaming {
    pub op: String,
    pub space: String,
    pub shares: u64,
    pub approvals: u64,
}

impl SharesNaming {
    pub fn line(&self) -> String {
        let (op, space) = (&self.op, &self.space);
        match (self.shares, self.approvals) {
            (s, 0) => format!(
                "{s} live guest share(s) in space `{space}` name `{op}`: the guest's calls to \
                 it are refused once the space serves this version"
            ),
            (0, a) => format!(
                "{a} live approval(s) for an agent or integration in space `{space}` name \
                 `{op}`: its calls to it are refused once the space serves this version"
            ),
            (s, a) => format!(
                "{s} live guest share(s) and {a} live approval(s) for an agent or integration \
                 in space `{space}` name `{op}`: their calls to it are refused once the space \
                 serves this version"
            ),
        }
    }
}

/// What a version changes in its ops and routines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpChanges {
    /// Removed, then renamed, then added; each by name.
    pub changes: Vec<OpChange>,
    /// The live guest shares naming each removed op, where they were
    /// counted ([`OpChanges::count_shares`]).
    pub shares: Vec<SharesNaming>,
}

fn names(doc: &Value, list: &str, key: &str) -> BTreeSet<String> {
    doc[list]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o[key].as_str().map(str::to_string))
        .collect()
}

impl OpChanges {
    /// The ops and routines of `doc` (the new version's artifact) against
    /// `prior_doc` (the old one's). `prior` and `schema` are the two
    /// schemas, for the derived ops a `prev` rename moves. Nothing is
    /// listed when there is no old version: every op is new then.
    pub fn between(
        prior_doc: Option<&Value>,
        prior: Option<&Schema>,
        doc: &Value,
        schema: &Schema,
    ) -> OpChanges {
        let Some(prior_doc) = prior_doc else {
            return OpChanges::default();
        };
        let map = prior.map(|p| NameMap::between(p, schema));
        let (before, after) = (names(prior_doc, "ops", "op"), names(doc, "ops", "op"));
        let mut changes = Vec::new();
        let mut reached = BTreeSet::new();
        let mut renamed = Vec::new();
        for op in &before {
            let to = map.as_ref().map_or_else(|| op.clone(), |m| m.op(op));
            if after.contains(op) {
                reached.insert(op.clone());
            } else if to != *op && after.contains(&to) {
                reached.insert(to.clone());
                renamed.push(OpChange::Renamed {
                    from: op.clone(),
                    op: to,
                });
            } else {
                changes.push(OpChange::Removed { op: op.clone() });
            }
        }
        changes.extend(renamed);
        changes.extend(
            after
                .iter()
                .filter(|o| !reached.contains(*o))
                .map(|o| OpChange::Added { op: o.clone() }),
        );
        let (rb, ra) = (
            names(prior_doc, "routines", "name"),
            names(doc, "routines", "name"),
        );
        changes.extend(
            rb.difference(&ra)
                .map(|r| OpChange::RoutineRemoved { routine: r.clone() }),
        );
        changes.extend(
            ra.difference(&rb)
                .map(|r| OpChange::RoutineAdded { routine: r.clone() }),
        );
        OpChanges {
            changes,
            shares: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// The ops removed.
    pub fn removed_ops(&self) -> Vec<String> {
        self.changes
            .iter()
            .filter_map(|c| match c {
                OpChange::Removed { op } => Some(op.clone()),
                _ => None,
            })
            .collect()
    }

    /// Count the live grants naming each removed op, per space, in `pool`'s
    /// grant registry (the deployment's own database): guest shares, and
    /// the approvals people gave agents and integrations (every other
    /// grant, a delegation's among them). One query; a registry not made
    /// yet holds none. The registry holds every tenant's grants, a tenant
    /// with a database of its own included.
    pub async fn count_shares(&mut self, pool: &Pool, at: u64) -> Result<(), String> {
        let removed = self.removed_ops();
        if removed.is_empty() {
            return Ok(());
        }
        let list = removed
            .iter()
            .map(|o| sql_lit(o))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = match pool
            .rows(&format!(
                "SELECT \"$space\", \"op\", \
                   count(*) FILTER (WHERE starts_with(\"grant_id\", {p})), \
                   count(*) FILTER (WHERE NOT starts_with(\"grant_id\", {p})) \
                 FROM \"$capabilitygrant\" \
                 WHERE \"op\" IN ({list}) \
                   AND \"revoked_at\" IS NULL AND \"expires\" > {at} \
                 GROUP BY 1, 2 ORDER BY 2, 1",
                p = sql_lit(SHARE_GRANT_PREFIX)
            ))
            .await
        {
            Ok(r) => r,
            Err(e) if e.is_missing_table() => return Ok(()),
            Err(e) => return Err(format!("the grant registry: {e}")),
        };
        self.shares = rows
            .into_iter()
            .filter_map(|r| {
                let g = |i: usize| r.get(i).cloned().flatten();
                Some(SharesNaming {
                    space: g(0)?,
                    op: g(1)?,
                    shares: g(2)?.parse().ok()?,
                    approvals: g(3)?.parse().ok()?,
                })
            })
            .collect();
        Ok(())
    }

    /// One line per change, then one per space with shares naming a
    /// removed op, each under the op it names.
    pub fn lines(&self) -> Vec<String> {
        let mut by_op: BTreeMap<&str, Vec<&SharesNaming>> = BTreeMap::new();
        for s in &self.shares {
            by_op.entry(s.op.as_str()).or_default().push(s);
        }
        let mut out = Vec::new();
        for c in &self.changes {
            out.push(c.to_string());
            if let OpChange::Removed { op } = c {
                for s in by_op.get(op.as_str()).into_iter().flatten() {
                    out.push(format!("    {}", s.line()));
                }
            }
        }
        out
    }

    /// The wire form: each change with its kind, its name, the name it had
    /// and its line; each share count.
    pub fn to_json(&self) -> Value {
        json!({
            "changes": self.changes.iter().map(|c| {
                let mut v = json!({
                    "kind": c.kind(),
                    "name": c.name(),
                    "routine": c.is_routine(),
                    "line": c.to_string(),
                });
                if let OpChange::Renamed { from, .. } = c {
                    v["from"] = Value::String(from.clone());
                }
                v
            }).collect::<Vec<_>>(),
            "shares": self.shares.iter().map(|s| json!({
                "op": s.op, "space": s.space, "shares": s.shares, "approvals": s.approvals,
            })).collect::<Vec<_>>(),
        })
    }

    /// Read the wire form back. An entry this client cannot read is left
    /// out rather than guessed at.
    pub fn from_json(v: &Value) -> OpChanges {
        let s = |x: &Value, k: &str| x[k].as_str().map(str::to_string);
        let changes = v["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let name = s(c, "name")?;
                let routine = c["routine"].as_bool() == Some(true);
                Some(match (c["kind"].as_str()?, routine) {
                    ("removed", false) => OpChange::Removed { op: name },
                    ("added", false) => OpChange::Added { op: name },
                    ("renamed", false) => OpChange::Renamed {
                        from: s(c, "from")?,
                        op: name,
                    },
                    ("removed", true) => OpChange::RoutineRemoved { routine: name },
                    ("added", true) => OpChange::RoutineAdded { routine: name },
                    _ => return None,
                })
            })
            .collect();
        let shares = v["shares"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| {
                Some(SharesNaming {
                    op: s(x, "op")?,
                    space: s(x, "space")?,
                    shares: x["shares"].as_u64()?,
                    // A door from before approvals were counted sends none.
                    approvals: x["approvals"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        OpChanges { changes, shares }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_apply::Program;

    fn program(src: &str) -> Program {
        Program::compile(src).expect("compiles")
    }

    fn lines(x: &Program, y: &Program) -> Vec<String> {
        OpChanges::between(Some(&x.doc), Some(&x.schema), &y.doc, &y.schema).lines()
    }

    /// A regression looks like a renamed hand-written op shown as nothing,
    /// a derived op of a `prev` rename shown as a removal and an addition,
    /// or a routine dropped with no line.
    #[test]
    fn removed_added_and_renamed_ops_and_routines_are_each_listed() {
        let x = program(
            "domain work @ 1.0.0\n\nentity boards {\n  name: text\n  acl (read, admin)\n}\n\n\
             op allBoards unbounded =\n  boards[id, name]\n\n\
             routine tidy {\n  trigger every 5m\n  run:\n    set boards(name == \"\") { name: \"untitled\" }\n}\n",
        );
        // `allBoards` renamed by hand to `everyBoard`; `boards` renamed with
        // `prev`, its link and derived ops with it; the routine gone.
        let y = program(
            "domain work @ 1.1.0\n\nentity projects (prev: boards) {\n  name: text\n  \
             acl (read, admin)\n}\n\nop everyBoard unbounded =\n  projects[id, name]\n",
        );
        let out = lines(&x, &y);
        assert!(
            out.contains(
                &"op `allBoards` removed: a call to it is refused once this version \
                           serves"
                    .to_string()
            ),
            "{out:#?}"
        );
        assert!(
            out.contains(&"op `everyBoard` added".to_string()),
            "{out:#?}"
        );
        assert!(
            out.contains(
                &"op `grantBoardsAccess` is renamed to `grantProjectsAccess` with its entity's \
                  `prev` rename; shares and approvals naming it follow unless the op \
                  now reaches more"
                    .to_string()
            ),
            "{out:#?}"
        );
        assert!(
            !out.iter().any(|l| l.contains("`grantBoardsAccess` removed")
                || l.contains("`grantProjectsAccess` added")),
            "{out:#?}"
        );
        assert!(
            out.contains(
                &"routine `tidy` removed: it stops running once this version serves".to_string()
            ),
            "{out:#?}"
        );
        // Read back off the wire, the same lines.
        let c = OpChanges::between(Some(&x.doc), Some(&x.schema), &y.doc, &y.schema);
        assert_eq!(OpChanges::from_json(&c.to_json()), c);
        // The same version against itself: nothing.
        assert!(lines(&x, &x).is_empty());
    }
}
