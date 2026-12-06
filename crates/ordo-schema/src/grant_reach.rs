//! What a `grant` block's lines open (`plan-federation-grants.md` 3).
//!
//! The one reading of a grant's lines: the last line that matches an op
//! decides it. The apply's expansion (`ordo_peer::consumer_grants::expand`)
//! and a plan's "who reads this table" ([`tables_read`]) both read here, so
//! a plan names exactly the grants the door would honour.

use std::collections::{BTreeMap, BTreeSet};

use ordo_syntax::{GrantDecl, GrantPattern};

use crate::Schema;

/// One line of a grant, ready to match op names.
pub enum Matcher {
    All,
    Op(String),
    Regex(regex::Regex),
    /// A pattern that did not compile: it is refused at the apply, and
    /// matches nothing.
    Broken,
}

/// The largest compiled pattern accepted. A real one is a few KiB.
const REGEX_SIZE_LIMIT: usize = 1 << 20;

impl Matcher {
    /// The matcher for one line's pattern. A regex matches the whole name.
    pub fn of(pattern: &GrantPattern) -> Result<Matcher, regex::Error> {
        Ok(match pattern {
            GrantPattern::All => Matcher::All,
            GrantPattern::Op(n) => Matcher::Op(n.clone()),
            GrantPattern::Regex(r) => Matcher::Regex(
                regex::RegexBuilder::new(&format!("^(?:{r})$"))
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()?,
            ),
        })
    }

    pub fn matches(&self, op: &str) -> bool {
        match self {
            Matcher::All => true,
            Matcher::Op(n) => n == op,
            Matcher::Regex(r) => r.is_match(op),
            Matcher::Broken => false,
        }
    }
}

/// Which ops `lines` grant, skipping line `skip`: the last line that
/// matches an op decides. Answers each granted op with its deciding line.
pub fn decide(
    m: &[Matcher],
    negated: &[bool],
    ops: &[String],
    skip: Option<usize>,
) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for op in ops {
        let last = (0..m.len())
            .rev()
            .filter(|i| Some(*i) != skip)
            .find(|i| m[*i].matches(op));
        if let Some(i) = last {
            if !negated[i] {
                out.insert(op.clone(), i);
            }
        }
    }
    out
}

/// Which lines of `g` take a grant away.
pub fn negated(g: &GrantDecl) -> Vec<bool> {
    g.lines.iter().map(|l| l.negated).collect()
}

/// **Who reads a table through this deployment's door**: each grant that
/// opens `std.<table>.list` or `std.<table>.get` of a native entity, by its
/// header (`grant note_viewer`, `grant provider hominem`), with the tables
/// it opens. What a plan names when a step changes a table another
/// deployment reads (`plan-evolution-federation.md` F1), and what a prune
/// lists. A pattern that is not a regex opens nothing here; the apply
/// refuses it.
pub fn tables_read(schema: &Schema) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for g in &schema.grants {
        let matchers: Vec<Matcher> = g
            .lines
            .iter()
            .map(|l| Matcher::of(&l.pattern).unwrap_or(Matcher::Broken))
            .collect();
        let negated = negated(g);
        for e in schema.entities.iter().filter(|e| e.external.is_none()) {
            let ops = [
                format!("std.{}.list", e.name),
                format!("std.{}.get", e.name),
            ];
            if !decide(&matchers, &negated, &ops, None).is_empty() {
                out.entry(g.header()).or_default().insert(e.name.clone());
            }
        }
    }
    out
}

/// The grants, by header, that open `table` to another deployment
/// ([`tables_read`]).
pub fn readers_of(schema: &Schema, table: &str) -> Vec<String> {
    tables_read(schema)
        .into_iter()
        .filter(|(_, t)| t.contains(table))
        .map(|(g, _)| g)
        .collect()
}
