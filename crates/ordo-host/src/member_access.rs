//! `MemberAccess`: the conformance tier's access checker over the
//! `member:<id>` token form.

use std::sync::Arc;

use ordo_api::{
    AccessChecker, AccessDecision, CallerKind, DoorRefusal, EmailGate, PeerRefused, TokenGate,
};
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

/// The person a `member:<id>` token names, when it has that form.
fn member_id(token: &str) -> Option<&str> {
    token
        .strip_prefix("member:")
        .filter(|id| id.starts_with("mem_") && !id.contains('\''))
}

/// `check` and `token_known` decide. The conformance tier has no
/// delegations, share grants, peers, anonymous door, tenants being set up,
/// step-up, address table or security stream, so each gate about one of
/// those has nothing to refuse and says so here.
#[async_trait::async_trait]
impl AccessChecker for MemberAccess {
    fn check(&self, token: &str, space: &str, _op: &str) -> AccessDecision {
        let Some(id) = member_id(token) else {
            return AccessDecision::Deny;
        };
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

    /// The form is all this tier issues: a string that is not one holds no
    /// live stream open.
    fn token_known(&self, token: &str) -> bool {
        member_id(token).is_some()
    }

    async fn token_gate(&self, _token: &str, _op: &str) -> TokenGate {
        TokenGate::Pass
    }
    fn anonymous_space(&self) -> Option<String> {
        None
    }
    fn caller_kind(&self, _token: &str) -> CallerKind {
        CallerKind::Person
    }
    fn not_ready(&self, _token: &str, _space: &str) -> Option<u64> {
        None
    }
    fn behind(&self, _token: &str, _space: &str) -> bool {
        false
    }
    fn presence_required(&self, _token: &str, _space: &str, _op: &str) -> bool {
        false
    }
    fn versions_disagree(&self, _token: &str, _space: &str, _op: &str) -> Option<String> {
        None
    }
    fn needs_deployment_token(&self, _token: &str, _space: &str, _op: &str) -> Option<String> {
        None
    }
    fn grant_killed(&self, _token: &str, _space: &str, _op: &str) -> Option<String> {
        None
    }
    fn peer_refused(&self, _token: &str, _space: &str, _op: &str) -> Option<PeerRefused> {
        None
    }
    fn peer_chain(&self, _token: &str) -> Vec<String> {
        Vec::new()
    }
    fn peer_from(&self, _token: &str) -> Option<String> {
        None
    }
    async fn email_required(&self, _token: &str, _principal: &str, _op: &str) -> Option<EmailGate> {
        None
    }
    fn record_refusal(
        &self,
        _token: Option<&str>,
        _space: Option<&str>,
        _op: &str,
        _why: DoorRefusal,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::member_id;

    #[test]
    fn only_a_member_token_is_known() {
        assert_eq!(member_id("member:mem_1"), Some("mem_1"));
        for t in ["", "forged", "member:", "member:1", "member:mem_' OR 1"] {
            assert_eq!(member_id(t), None, "{t}");
        }
    }
}
