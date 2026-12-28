//! The console's calls to its deployment's door, each made as the signed-in
//! person with the token the identity service gave them
//! (`plan-identity-service.md` 5.4 step 5). Their touch rides in the
//! token's `touched_at`, so the door decides presence itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::door::{DoorClient, DoorError};
use crate::error::ConsoleError;
use crate::server::VERSIONS;

/// How long the door keeps a person present after a touch.
pub const PRESENCE_SECS: u64 = 300;

/// The door of the one deployment this console manages. Cheap to clone.
#[derive(Clone)]
pub struct DeploymentDoor {
    /// The deployment's own space, where platform ops are called.
    space: String,
    client: DoorClient,
    /// The deployment has been seen with a program in force. It is not
    /// asked again: a program is replaced, never removed.
    applied: Arc<AtomicBool>,
}

impl std::fmt::Debug for DeploymentDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeploymentDoor({:?})", self.client)
    }
}

impl DeploymentDoor {
    pub fn new(space: &str, client: DoorClient) -> DeploymentDoor {
        DeploymentDoor {
            space: space.to_string(),
            client,
            applied: Arc::default(),
        }
    }

    pub fn client(&self) -> &DoorClient {
        &self.client
    }

    /// This door, called as the person `token` names.
    pub fn as_person(&self, token: &str) -> DoorAs<'_> {
        DoorAs {
            door: self,
            token: token.to_string(),
        }
    }
}

/// The door, bound to one person. Every call the console makes at the door
/// goes through one of these. The token is a credential, so this has no
/// `Debug`.
pub struct DoorAs<'a> {
    door: &'a DeploymentDoor,
    token: String,
}

impl DoorAs<'_> {
    /// Is there an app to read? A deployment with no program refuses its
    /// app with a plain `503`, so the signed-in deployment owner is told the
    /// reason here, from the deployment's own history. A read of that
    /// history that fails says nothing: the call behind it reports.
    async fn app_is_served(&self) -> Result<(), ConsoleError> {
        if self.door.applied.load(Ordering::Relaxed) {
            return Ok(());
        }
        let history = self.op(VERSIONS, true, &json!({ "limit": 1 })).await;
        match history
            .ok()
            .as_ref()
            .and_then(|rows| rows.first()?.get("active"))
        {
            Some(Value::Null) => Err(ConsoleError::NoProgram),
            Some(_) => {
                self.door.applied.store(true, Ordering::Relaxed);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// The door's `presence_required` is the same step-up the console asks
    /// for itself: the page takes a fresh touch at the identity service and
    /// runs the call once more (5.4 step 6).
    fn answer<T>(&self, r: Result<T, DoorError>) -> Result<T, ConsoleError> {
        r.map_err(|e| match &e {
            DoorError::Refused { code, .. } if code == "presence_required" => {
                ConsoleError::StepUpNeeded {
                    window_secs: PRESENCE_SECS,
                }
            }
            _ => ConsoleError::Door(e),
        })
    }

    /// Call a platform op in the deployment's own space.
    pub async fn op(
        &self,
        name: &str,
        read: bool,
        params: &Value,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.answer(
            self.door
                .client
                .op(name, &self.door.space, &self.token, read, params)
                .await,
        )
    }

    /// The same, for a write that needs presence.
    pub async fn op_present(&self, name: &str, params: &Value) -> Result<Vec<Value>, ConsoleError> {
        self.op_present_within(name, params, self.door.client.call_timeout())
            .await
    }

    /// A presence-bound write whose idempotency key belongs to the page's
    /// logical action, including retries after a passkey touch.
    pub async fn op_present_keyed(
        &self,
        name: &str,
        params: &Value,
        key: &str,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.answer(
            self.door
                .client
                .with_idempotency_key(key)
                .op(name, &self.door.space, &self.token, false, params)
                .await,
        )
    }

    /// [`DoorAs::op_present`], allowed `timeout`: an apply runs schema
    /// changes and may wait for another apply's lock.
    pub async fn op_present_within(
        &self,
        name: &str,
        params: &Value,
        timeout: std::time::Duration,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.answer(
            self.door
                .client
                .op_within(name, &self.door.space, &self.token, false, params, timeout)
                .await,
        )
    }

    /// A write in a tenant's own space: the tenant ops the door opens to
    /// the deployment's people (`deployment_access::TENANT_OPS_OPEN`), each with
    /// a fresh touch (owner, 2026-10-29).
    pub async fn op_present_in(
        &self,
        space: &str,
        name: &str,
        params: &Value,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.answer(
            self.door
                .client
                .op(name, space, &self.token, false, params)
                .await,
        )
    }

    /// [`DoorAs::op_present_in`] for a delete op, which the door serves on
    /// `DELETE` only.
    pub async fn delete_present_in(
        &self,
        space: &str,
        name: &str,
        params: &Value,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.answer(
            self.door
                .client
                .op_delete(name, space, &self.token, params)
                .await,
        )
    }

    /// A read in a tenant's own space, with a fresh touch: the door takes
    /// a deployment caller in a tenant only with one, read or not.
    pub async fn read_present_in(
        &self,
        space: &str,
        name: &str,
        params: &Value,
    ) -> Result<Vec<Value>, ConsoleError> {
        self.app_is_served().await?;
        self.answer(
            self.door
                .client
                .op(name, space, &self.token, true, params)
                .await,
        )
    }

    /// One page of a tenant's own security record, `GET /security/events`
    /// (`plan-console.md` 4.8), from full-stream index `from`.
    pub async fn tenant_events(
        &self,
        space: &str,
        from: u64,
        limit: u64,
    ) -> Result<Value, ConsoleError> {
        let path = format!(
            "/security/events?space={}&from={from}&limit={limit}",
            crate::door::encode(space)
        );
        self.answer(self.door.client.get(&path, Some(&self.token), None).await)
    }

    /// One space's usage records from `GET /usage` (`plan-console.md` 4.9):
    /// one record a period between `from` and `to`, and one for each gap.
    pub async fn usage(&self, space: &str, from: u64, to: u64) -> Result<Vec<Value>, ConsoleError> {
        self.app_is_served().await?;
        let path = format!(
            "/usage?space={}&from={from}&to={to}",
            crate::door::encode(space)
        );
        self.answer(
            self.door
                .client
                .get_lines(&path, Some(&self.token), Some(&self.door.space))
                .await,
        )
    }

    /// The door's readiness answer, which names the tenants this node holds
    /// closed (`quarantined`).
    pub async fn ready(&self) -> Result<Value, ConsoleError> {
        // As the deployment's caller: an anonymous asker gets the status only.
        self.as_owner("/health/ready").await
    }

    /// `GET path` on the door as this person.
    pub(crate) async fn as_owner(&self, path: &str) -> Result<Value, ConsoleError> {
        self.answer(
            self.door
                .client
                .get(path, Some(&self.token), Some(&self.door.space))
                .await,
        )
    }

    /// Health from the door (`plan-console.md` 4.1): ready, deep and
    /// deploy. Each part answers on its own, so one that fails does not
    /// hide the others.
    pub async fn health(&self) -> Value {
        fn part(r: Result<Value, ConsoleError>) -> Value {
            match r {
                Ok(v) => v,
                Err(e) => json!({"error": e.code(), "message": e.to_string()}),
            }
        }
        let ready = self.as_owner("/health/ready").await;
        let deploy = self.as_owner("/health/deploy").await;
        let deep = self.as_owner("/health/deep").await;
        json!({"ready": part(ready), "deep": part(deep), "deploy": part(deploy)})
    }

    /// The deployment's own space, where platform ops are called.
    pub async fn home_space(&self) -> Result<String, ConsoleError> {
        Ok(self.door.space.clone())
    }

    /// Whether the door answers at all: `GET /health/live`, anonymous. The
    /// Deployment screen's check (`plan-identity-service.md` 6).
    pub async fn reachable(&self) -> Result<Value, ConsoleError> {
        Ok(self.door.client.get("/health/live", None, None).await?)
    }
}
