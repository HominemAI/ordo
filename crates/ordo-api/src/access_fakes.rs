//! The one permissive base for a test's stand-in [`AccessChecker`].
//!
//! Every gate on [`AccessChecker`] is required, so that a wrapper which
//! forgets one does not compile. A test that is about one gate should not
//! restate the others, so it implements [`PermissiveAccess`]: `check`, and
//! the gates it is about. Behind `test-support`: a deployment's build never
//! holds these answers.

use crate::spec::{
    AccessChecker, AccessDecision, CallerKind, DoorRefusal, EmailGate, PeerRefused, TokenGate,
};

/// An [`AccessChecker`] whose every gate but `check` lets the call through
/// unless the test says otherwise.
#[async_trait::async_trait]
pub trait PermissiveAccess: Send + Sync {
    fn check(&self, token: &str, space: &str, op: &str) -> AccessDecision;

    async fn token_gate(&self, _token: &str, _op: &str) -> TokenGate {
        TokenGate::Pass
    }
    fn token_known(&self, _token: &str) -> bool {
        true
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

#[async_trait::async_trait]
impl<T: PermissiveAccess> AccessChecker for T {
    fn check(&self, token: &str, space: &str, op: &str) -> AccessDecision {
        PermissiveAccess::check(self, token, space, op)
    }
    async fn token_gate(&self, token: &str, op: &str) -> TokenGate {
        PermissiveAccess::token_gate(self, token, op).await
    }
    fn token_known(&self, token: &str) -> bool {
        PermissiveAccess::token_known(self, token)
    }
    fn anonymous_space(&self) -> Option<String> {
        PermissiveAccess::anonymous_space(self)
    }
    fn caller_kind(&self, token: &str) -> CallerKind {
        PermissiveAccess::caller_kind(self, token)
    }
    fn not_ready(&self, token: &str, space: &str) -> Option<u64> {
        PermissiveAccess::not_ready(self, token, space)
    }
    fn behind(&self, token: &str, space: &str) -> bool {
        PermissiveAccess::behind(self, token, space)
    }
    fn presence_required(&self, token: &str, space: &str, op: &str) -> bool {
        PermissiveAccess::presence_required(self, token, space, op)
    }
    fn versions_disagree(&self, token: &str, space: &str, op: &str) -> Option<String> {
        PermissiveAccess::versions_disagree(self, token, space, op)
    }
    fn grant_killed(&self, token: &str, space: &str, op: &str) -> Option<String> {
        PermissiveAccess::grant_killed(self, token, space, op)
    }
    fn peer_refused(&self, token: &str, space: &str, op: &str) -> Option<PeerRefused> {
        PermissiveAccess::peer_refused(self, token, space, op)
    }
    fn peer_chain(&self, token: &str) -> Vec<String> {
        PermissiveAccess::peer_chain(self, token)
    }
    fn peer_from(&self, token: &str) -> Option<String> {
        PermissiveAccess::peer_from(self, token)
    }
    async fn email_required(&self, token: &str, principal: &str, op: &str) -> Option<EmailGate> {
        PermissiveAccess::email_required(self, token, principal, op).await
    }
    fn record_refusal(&self, token: Option<&str>, space: Option<&str>, op: &str, why: DoorRefusal) {
        PermissiveAccess::record_refusal(self, token, space, op, why)
    }
}
