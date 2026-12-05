//! A signed-in person's arrival at a tenant: the tenant's admission, and
//! what the sign-in's answer says about it.
//!
//! A leaf: it names the state and no route.

use ordo_identity::Timestamp;
use serde_json::{json, Value};

use super::state::AuthState;

/// What a sign-in says about its arrival at a tenant. A refused arrival
/// that still carried a claim code is told the code is no longer read and
/// which setting admits a first-comer: the same words whatever the
/// tenant's policy, so they disclose nothing about it (owner, 2026-10-30).
pub fn admission_answer(space: &str, outcome: &str, body: &Value) -> Value {
    let mut a = json!({"space": space, "outcome": outcome});
    let carried_code = body
        .get("claim_code")
        .and_then(|v| v.as_str())
        .is_some_and(|c| !c.trim().is_empty());
    if outcome == "refused" && carried_code {
        a["message"] = json!(crate::admission::CLAIM_CODE_GONE);
        a["setting"] = json!(crate::admission::FIRST_COMER_SETTING);
    }
    a
}

/// Run the tenant's admission for a person who has just signed in.
///
/// Every failure is `refused`, and the stream keeps the reason: a person who
/// is signed in is not owed an account of which tenants exist.
pub(super) async fn arrive(
    auth: &AuthState,
    principal: &str,
    space: &str,
    body: &Value,
    provider: Option<crate::admission::Via<'_>>,
    now: Timestamp,
) -> &'static str {
    use crate::admission::{Arrival, Outcome};
    let Some(admission) = auth.enrolment().and_then(|e| e.admission.clone()) else {
        auth.record_refusal("auth.complete", "admission-not-wired", now);
        return "refused";
    };
    let text = |k: &str| body.get(k).and_then(|v| v.as_str());
    let arrival = Arrival {
        ticket: text("invitation"),
        provider,
    };
    match admission.on_arrival(principal, space, &arrival).await {
        Ok(Outcome::Admitted { .. }) => "admitted",
        Ok(Outcome::AlreadyMember { .. }) => "already-member",
        Ok(Outcome::Refused) => "refused",
        Err(_) => {
            auth.record_refusal("auth.complete", "admission-unavailable", now);
            "refused"
        }
    }
}
