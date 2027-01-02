//! Running a platform op: `execute`, and the bodies of `callersOf`, the
//! person's own tenants and `std.peer.setGrantee`.

use ordo_api::{BoundParams, ExecError, ExecResult, OpSpec};
use ordo_identity::principal::{PrincipalId, SpaceId, Timestamp};
use ordo_identity::AccessEngine;
use serde_json::json;

use super::families::declared;
use super::handles::wired;
use super::run_family::Call;
use super::PlatformOps;

impl PlatformOps {
    /// Run a platform op. `caller` is the principal the door proved.
    ///
    /// The op's family runs it ([`Self::run_family`]). A name with no row is
    /// not a platform op, and `PlatformExecutor` never sends one here.
    pub fn execute<'a>(
        &'a self,
        op: &'a OpSpec,
        space: &'a str,
        bound: &'a BoundParams,
        caller: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<ExecResult, ExecError>> {
        let name = op.name.as_str();
        let found = declared(name)
            .ok_or_else(|| ExecError::internal(format!("`{name}` is not a platform op")));
        let call = Call {
            name,
            space,
            bound,
            caller,
        };
        match found {
            Ok((family, decl)) => Box::pin(async move {
                let answer = self.run_family(family, call).await;
                if is_deployment_person(&self.engine(), space, caller) {
                    return answer.map_err(ExecError::for_deployment);
                }
                answer.map(|mut told| {
                    for row in &mut told.rows {
                        leave_out(row, decl.deployment_only);
                    }
                    told
                })
            }),
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    /// `std.peer.setGrantee` (`plan-federation-service-spaces.md` I5). The
    /// door has already let only an owner of `space` through (`owner_only`).
    /// The granter is asked once, for that person, from `space`: it checks
    /// they own the space they name there and writes its row. Nothing is
    /// written here, and the granter's refusal is the answer.
    pub(super) async fn peer_set_grantee(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let peer = wired(&self.peer, "the ops between deployments", "for them")?;
        let reads = peer.reads.get().ok_or_else(|| {
            ordo_peer::peer_client::PeerClientError::Setting {
                setting: crate::identity_keys::URL_ENV.into(),
                why: "is unset, or the grantee key could not be derived, so this deployment \
                      has no client for another deployment's door"
                    .into(),
            }
            .to_exec_error()
        })?;
        let text = |k: &str| {
            bound
                .0
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
        };
        let on = bound.0.get("on").and_then(|v| v.as_bool()) == Some(true);
        if !ordo_identity::principal::well_formed_space(text("space")) {
            return Err(ExecError::new(
                ordo_api::ErrorCode::InvalidParam,
                format!(
                    "`$space` `{}` is not a space id (letters, digits, `_` and `-`, at most {}). \
                     Fix: pass the id of the space at the granter, from its `std.person.tenants`",
                    text("space"),
                    ordo_identity::principal::MAX_SPACE_LEN
                ),
            ));
        }
        let principal = person(&self.engine(), space, caller);
        let answer = reads
            .set_grantee(
                &peer.pool,
                &principal.0,
                space,
                text("peer"),
                text("space"),
                on,
            )
            .await?;
        Ok(ExecResult {
            position: None,
            rows: answer["rows"].as_array().cloned().unwrap_or_default(),
            next_cursor: None,
        })
    }

    /// `std.person.tenants`. The person is the caller the door proved; there
    /// is no parameter, so no other person can be asked about. Read from the
    /// engine the door decides with, so a suspended or removed membership is
    /// as fresh here as it is at the door.
    ///
    /// In the deployment's own space the door also lets in a person with no
    /// seat there (ask 37). `caller` is then their principal id, and the
    /// engine opened the call only if no member here holds that string as
    /// a member id, so [`person`] cannot read it as somebody else.
    pub(super) async fn my_tenants(
        &self,
        space: &str,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let engine = self.engine();
        let person = person(&engine, space, caller);
        let mut rows = Vec::new();
        // The seats and their roles are read where `GET /auth/spaces` reads
        // them. A tenant's name is the creator's label in the control
        // database; a deployment wired without it, and a space the
        // deployment did not mint (its own home), answer null. A guest
        // seat has a null role (`plan-sharing.md` §3.1, G6).
        let pool = self.tenants.as_ref().map(|t| &t.pool);
        for seat in crate::person_seats::seats(&engine, pool, &person).await {
            let status = match seat.status {
                ordo_identity::principal::MembershipStatus::Active => "active",
                ordo_identity::principal::MembershipStatus::Suspended => "suspended",
            };
            let mut row = json!({
                "space": seat.space,
                "name": seat.tenant.as_ref().map(|t| t.name.clone()),
                "role": seat.role,
                "status": status,
            });
            // 27ar: whether the tenant itself is paused, and how. The layer
            // outside a paused tenant is where a person learns it.
            crate::pause::list_state(&mut row, seat.tenant.as_ref());
            rows.push(row);
        }
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }

    pub(super) async fn callers_of(
        &self,
        space: &str,
        bound: &BoundParams,
        caller: &str,
    ) -> Result<ExecResult, ExecError> {
        let target = bound
            .0
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ExecError::internal("`$op` did not reach the platform op"))?;
        let space = SpaceId(space.to_string());
        // `caller` is the asker's member id in this space (E1); the engine
        // is asked about the person. A caller with no membership here (a
        // capability token) is asked about as it arrived.
        // One snapshot for the resolution, the gate and the answer, so a
        // swap landing between them cannot have them read different engines.
        let engine = self.engine();
        let asker = person(&engine, &space.0, caller);

        // The enumeration rule. An op outside the asker's own scoped catalog
        // and an op nobody registered are ONE answer, so the parameter
        // enumerates nothing — the door's non-enumerability rule, applied to
        // an argument instead of a path. `membership_reaches` is the same
        // predicate `callers_of` reports with, so the gate and the answer
        // cannot come to disagree about who is included.
        if !engine.membership_reaches(&space, &asker, target) {
            return Err(ExecError::new(
                ordo_api::ErrorCode::NotFound,
                "no such op, or one you may not call — which answer this is, \
                 is deliberately not disclosed",
            ));
        }

        let now = Timestamp((self.now)());
        // The token column. A registry that cannot answer is a REFUSAL, not
        // an empty column: rule 4's exhaustiveness is the property, and an
        // answer missing its tokens while looking complete is what kept this
        // op unbuilt.
        let records = self
            .grants
            .callers_of(&space, target, now)
            .await
            .map_err(|e| {
                crate::people_ops::unanswered(
                    e,
                    "the grant registry could not answer, so `callersOf` would have been \
                     exhaustive only in the role columns; refusing rather than answering \
                     partially",
                )
            })?;

        // The delegation column, on the same terms as the token one: a
        // registry that cannot answer is a REFUSAL, not an empty column. An
        // answer that quietly omitted everyone acting as somebody else while
        // looking complete is the exact failure rule 4 forbids, and it would
        // omit the callers hardest to notice by any other means.
        let delegations = match &self.delegations {
            Some(reg) => reg.live_in(&space, now).await.map_err(|e| {
                crate::people_ops::unanswered(
                    e,
                    "the delegation registry could not answer, so `callersOf` would have \
                     omitted every caller acting on somebody else's behalf; refusing rather \
                     than answering partially",
                )
            })?,
            None => Vec::new(),
        };

        let mut rows: Vec<serde_json::Value> = engine
            .callers_of(&space, target, &records, &delegations, now)
            .into_iter()
            .map(|c| {
                json!({
                    "principal": c.principal.0,
                    "via": c.via.kind(),
                    "detail": c.via.detail(),
                })
            })
            .collect();
        // The grantees this space let in that may call the op as themselves
        // (`plan-federation-service-spaces.md` I3), read where the door
        // reads them.
        if let Some(door) = self.peer.as_ref().and_then(|p| p.door.get()) {
            let reads = engine.reads_in(&space, target);
            for (grantee, from) in door.let_in_callers(&space.0, target, reads) {
                rows.push(json!({
                    "principal": crate::peer_door::agent(&grantee),
                    "via": "let-in",
                    "detail": format!("calling space {from}"),
                }));
            }
        }
        Ok(ExecResult {
            position: None,
            rows,
            next_cursor: None,
        })
    }
}

/// Did a deployment token's person make this call? By the `sub` the door
/// hands over, which no member's id can stand in for: a member of `space` is
/// a tenant's person whatever their id looks like. An app session is never
/// one, whatever role it holds.
fn is_deployment_person(engine: &AccessEngine, space: &str, caller: &str) -> bool {
    crate::deployment_access::is_person_sub(caller)
        && engine
            .principal_of_member(&SpaceId(space.to_string()), caller)
            .is_none()
}

/// Take `fields` out of an answer's row, at any depth.
fn leave_out(row: &mut serde_json::Value, fields: &[&str]) {
    if fields.is_empty() {
        return;
    }
    match row {
        serde_json::Value::Object(map) => {
            map.retain(|k, _| !fields.contains(&k.as_str()));
            map.values_mut().for_each(|v| leave_out(v, fields));
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| leave_out(v, fields)),
        _ => {}
    }
}

/// The person behind `caller`, the member id the door proved in `space`. A
/// caller with no membership there (a capability token, or a person the
/// own space's opening let in) is the person as it arrived.
pub(super) fn person(engine: &AccessEngine, space: &str, caller: &str) -> PrincipalId {
    engine
        .principal_of_member(&SpaceId(space.to_string()), caller)
        .cloned()
        .unwrap_or_else(|| PrincipalId(caller.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A member whose id is spelled like a deployment person's is a tenant's
    /// person still; a deployment person is a member nowhere.
    #[test]
    fn a_members_id_never_makes_a_deployment_person() {
        let program = ordo_conformance::Fixture::from_source(
            "entity notes (key: nte) {\n  title: text\n}\n\nop listNotes =\n  notes[id, title]\n",
            "",
        )
        .expect("compiles");
        let member = ["spc_a", "p_1", "owner", "active", "usr_eve"];
        let engine =
            crate::engine_from_members(&program, &[member.map(|c| Some(c.to_string())).to_vec()])
                .expect("the engine builds");
        for (space, caller, is) in [
            ("spc_a", "p_1", false),
            ("spc_a", "p_2", true),
            ("spc_a", "breakglass:ops", true),
            ("spc_a", "m_1", false),
            ("spc_a", "mem_1", false),
        ] {
            assert_eq!(is_deployment_person(&engine, space, caller), is, "{caller}");
        }
    }

    #[test]
    fn a_field_is_left_out_at_any_depth_and_nothing_else_is() {
        let mut row = json!({"level": "high", "window": 5, "items": [{"level": 1, "op": "x"}]});
        leave_out(&mut row, &["level"]);
        assert_eq!(row, json!({"window": 5, "items": [{"op": "x"}]}));
    }
}
