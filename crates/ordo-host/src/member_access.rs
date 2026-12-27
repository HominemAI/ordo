//! `MemberAccess`: the conformance tier's access checker over the
//! `member:<id>` token form.

use std::sync::Arc;

use ordo_api::{AccessChecker, AccessDecision};
use ordo_conformance::{Pg, RunOnPsql};
use ordo_write::Fixture;

#[cfg(doc)]
use crate::{spaces, IdentityAccess};

/// is `member:<id>`, and the principal must exist in the space's `members`
/// entity. A missing member, an unknown space, and a malformed token are
/// one `Deny` — never distinct answers (enumeration).
pub struct MemberAccess {
    pub fixture: Arc<Fixture>,
    pub pg: Pg,
}

impl MemberAccess {
    /// This checker's fixture bound to one space.
    ///
    /// Cut per call and not cached, unlike [`spaces::Spaces`]'s views,
    /// because the two are paying for different things: a view is on the
    /// request's execution path and is cut once per space per version,
    /// while this is the conformance tier's access checker and a deployment
    /// runs [`IdentityAccess`] instead. Stated rather than left to be
    /// discovered: a real door doing a schema clone per check would be a
    /// cost worth caching, and if this one ever becomes that, this is the
    /// line to change.
    fn scoped(&self, space: &str) -> Fixture {
        self.fixture.in_space(space)
    }
}

impl AccessChecker for MemberAccess {
    fn check(&self, token: &str, space: &str, _op: &str) -> AccessDecision {
        let Some(id) = token.strip_prefix("member:") else {
            return AccessDecision::Deny;
        };
        if !id.starts_with("mem_") || id.contains('\'') {
            return AccessDecision::Deny;
        }
        // **The space the request named**, not the one this fixture was
        // built in. This used to compare the space against a constant and
        // deny everything else, which was a single-space host refusing
        // honestly; with the host serving many, the same refusal would
        // deny every tenant but one. The membership query is the whole
        // answer either way, and it is per space because `in_space` is
        // what confines its statement. An unprovisioned space simply has
        // no `members` row to find, which is the same `Deny` a
        // non-member gets and discloses nothing about which spaces exist.
        let scoped = self.scoped(space);
        let visible = scoped
            .run_case_params(
                &self.pg,
                "members(id == $m)[displayName]",
                &[("m", &format!("\"{id}\""))],
            )
            .map(|rows| rows.as_array().map(|a| !a.is_empty()).unwrap_or(false))
            .unwrap_or(false);
        if visible {
            AccessDecision::allow(id)
        } else {
            AccessDecision::Deny
        }
    }
}
