//! **The deployment's one client to another deployment's door**: the step
//! before it in its chain (`plan-versions.md` §3.1, owner ruling 2026-11-24
//! on Q11).
//!
//! The promotion gate reads the version it promotes from the step before,
//! never from the caller. It reads it as the person promoting: the bearer
//! is that person's own token for the step before, from the same sign-in at
//! the identity service. No machine key is involved.
//!
//! # Where it reaches
//!
//! The address recorded on this deployment for the step before
//! ([`crate::environments::Door`]). `https://` anywhere; plain `http://`
//! to loopback; plain `http://` to another host only with
//! `ORDO_PROMOTION_PLAIN_HTTP=on`, because the person's token would cross
//! the wire in the clear. It is the deployment owner's own deployment, so
//! it is reached directly and not through the egress kernel, which is for
//! hosts a customer names (the rule `identity_keys` follows for the
//! identity service).
//!
//! # What it sends and keeps
//!
//! One `GET /op/std.deployment.versionSource`, bound to the step before's
//! own space, with the bearer. The token is held for that one request and
//! never stored or logged. The answer is bounded to 4 MiB.
//!
//! Staging reaches production through the same client for a clone
//! (`plan-versions.md` §3.4): one `POST /op/std.deployment.cloneOut`, as the
//! person cloning, with their own token for production. That answer carries
//! the sealed bundle and is bounded to [`MAX_CLONE_BYTES`].
//!
//! Production reads staging's signed rehearsal of a step the same way
//! (`crate::rehearsals`): one `GET /op/std.deployment.rehearsals`, as the
//! person accepting, with their own token for staging.
//!
//! # One error
//!
//! Every call goes through the one door client
//! ([`ordo_door_client::DoorClient`], shared with the console, the CLI
//! and the peer client; owner 2026-12-05). Every failure is a
//! [`StepDoorError`]: a bad recorded address, or the door client's typed
//! [`DoorError`] kept whole with the address, which says whether a retry
//! can help and what to do.

use std::fmt;
use std::time::Duration;

use ordo_door_client::{Action, DoorClient, DoorError, DoorRequest, DoorUrl};
use serde_json::Value;

/// `on` lets a step before's door be plain `http://` to a host that is not
/// loopback.
pub const PLAIN_HTTP_ENV: &str = "ORDO_PROMOTION_PLAIN_HTTP";

/// **A stored version as a promotion's source.**
pub const VERSION_SOURCE: &str = "std.deployment.versionSource";

/// Production: one tenant, masked and sealed to an environment's key
/// (`crate::clones`, which re-exports it).
pub const CLONE_OUT: &str = "std.deployment.cloneOut";

/// The signed rehearsals a deployment holds, and its signing key
/// (`crate::rehearsals`, which re-exports it).
pub const REHEARSALS: &str = "std.deployment.rehearsals";

/// The largest answer read from the step before, by default
/// (`ORDO_PROMOTION_MAX_ANSWER_BYTES`, 64 KiB to 256 MiB).
pub const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;

/// How long one read may take by default, connect to last byte
/// (`ORDO_PROMOTION_READ_TIMEOUT_SECS`, 1 to 3600).
pub const READ_SECS: u64 = 30;

/// The largest clone answer read from production unless `clone.max_size`
/// says otherwise: the sealed bundle, base64, with its record.
pub const MAX_CLONE_BYTES: usize = 64 * 1024 * 1024;

/// How long a clone may take by default, connect to last byte: production
/// masks and seals the whole tenant before it answers
/// (`ORDO_PROMOTION_CLONE_TIMEOUT_SECS`, 30 to 3600).
pub const CLONE_SECS: u64 = 300;

static ANSWER_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(MAX_ANSWER_BYTES as u64);
static READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(READ_SECS);
static CLONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(CLONE_SECS);

/// Set the step door's limits from the deployment's settings: the largest
/// answer, how long a read may take and how long a clone may take. Called
/// once at boot, like `ordo_signin::federation::set_fetch_timeout_secs`;
/// the host checks the ranges.
pub fn set_limits(max_answer_bytes: u64, read_secs: u64, clone_secs: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    ANSWER_BYTES.store(max_answer_bytes, Relaxed);
    READ.store(read_secs, Relaxed);
    CLONE.store(clone_secs, Relaxed);
}

/// The largest answer in force, in bytes.
pub fn max_answer_bytes() -> usize {
    ANSWER_BYTES.load(std::sync::atomic::Ordering::Relaxed) as usize
}

/// How long one read may take, in force.
pub fn read_secs() -> u64 {
    READ.load(std::sync::atomic::Ordering::Relaxed)
}

/// How long a clone may take, in force.
pub fn clone_secs() -> u64 {
    CLONE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether `ORDO_PROMOTION_PLAIN_HTTP=on` in this process.
pub fn plain_http_allowed() -> bool {
    ordo_env::switch_on(PLAIN_HTTP_ENV, false)
}

/// Why reading from the step before failed, and what to do.
#[derive(Debug)]
pub enum StepDoorError {
    /// The recorded address is not usable. Record it again.
    Address { address: String, why: String },
    /// The call failed: the door client's own error, whole. Its case says
    /// what it was (not reached, refused, no such version, an answer that
    /// cannot be read) and whether a retry can help.
    /// Boxed: the refusals that carry it stay small.
    Door {
        address: String,
        error: Box<DoorError>,
    },
    /// The step before answered something this cannot read: no row, or
    /// a row its caller cannot read. Not the door client's: the answer
    /// came whole and this is the reading of it.
    Answer { address: String, why: String },
}

impl StepDoorError {
    /// What a caller can do: retry, refuse, or fix the address.
    pub fn action(&self) -> Action {
        match self {
            StepDoorError::Address { .. } => Action::FixInput,
            StepDoorError::Door { error, .. } => error.action(),
            StepDoorError::Answer { .. } => Action::Refuse,
        }
    }

    /// Whether the same request could succeed later.
    pub fn retryable(&self) -> bool {
        self.action() == Action::Retry
    }

    /// The most it reads, when the answer ran past it: a limit to raise.
    pub fn too_large(&self) -> Option<usize> {
        match self.door_error() {
            Some(DoorError::TooLarge { max, .. }) => Some(*max),
            _ => None,
        }
    }

    /// The door client's error, when the call itself failed.
    pub fn door_error(&self) -> Option<&DoorError> {
        match self {
            StepDoorError::Door { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for StepDoorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unreachable = |f: &mut fmt::Formatter<'_>, address: &str, cause: &dyn fmt::Display| {
            write!(
                f,
                "the deployment at {address} could not be reached ({cause}). Check it is \
                 running, then try again"
            )
        };
        match self {
            StepDoorError::Address { address, why } => {
                write!(f, "the address `{address}` {why}")
            }
            StepDoorError::Answer { address, why } => {
                write!(f, "the deployment at {address} answered {why}")
            }

            StepDoorError::Door { address, error } => match error.as_ref() {
                DoorError::Refused {
                    status: status @ (401 | 403),
                    message,
                    ..
                } => write!(
                    f,
                    "the deployment at {address} refused your sign-in ({status}: {message}). \
                     This reads there as you: sign in to it through the same identity service \
                     as this deployment (`ordo login`), as an admin of both"
                ),
                DoorError::Refused {
                    status: 404,
                    message,
                    ..
                } => write!(
                    f,
                    "the deployment at {address} has no such version: {message}"
                ),
                DoorError::Refused {
                    status, message, ..
                } => write!(
                    f,
                    "the deployment at {address} answered {status}: {message}"
                ),
                DoorError::Busy {
                    status, message, ..
                }
                | DoorError::Failed {
                    status, message, ..
                } => unreachable(f, address, &format!("{status}: {message}")),
                DoorError::TimedOut { secs, .. } => {
                    unreachable(f, address, &format!("no answer in {secs} seconds"))
                }
                DoorError::Unreachable { cause, .. } => unreachable(f, address, cause),
                DoorError::Protocol { cause, .. } => unreachable(f, address, cause),
                DoorError::Unreadable { status, why, .. } => {
                    write!(f, "the deployment at {address} answered {status} {why}")
                }
                DoorError::TooLarge { max, .. } => write!(
                    f,
                    "the deployment at {address} answered more than {} MiB",
                    max / (1024 * 1024)
                ),
                other => write!(f, "the deployment at {address}: {other}"),
            },
        }
    }
}

impl std::error::Error for StepDoorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StepDoorError::Door { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// The step before's door, parsed.
#[derive(Debug, Clone)]
pub struct StepDoor {
    client: DoorClient,
    address: String,
}

impl StepDoor {
    /// `https://host[:port]`, or `http://` to loopback; plain `http://`
    /// elsewhere only when `plain_ok` (`ORDO_PROMOTION_PLAIN_HTTP=on`).
    pub fn parse(address: &str, plain_ok: bool) -> Result<StepDoor, StepDoorError> {
        let address = address.trim().trim_end_matches('/').to_string();
        let url = DoorUrl::parse(&address).map_err(|e| StepDoorError::Address {
            address: address.clone(),
            why: format!(
                "is not usable (it {}). Give it as https://host[:port], where that \
                 deployment's door answers",
                e.why()
            ),
        })?;
        if url.plain_to_remote() && !plain_ok {
            return Err(StepDoorError::Address {
                address,
                why: format!(
                    "is plain http:// to a host that is not loopback, and promoting sends \
                     your sign-in there. Use https://, or set {PLAIN_HTTP_ENV}=on if the two \
                     deployments share a private network you trust"
                ),
            });
        }
        Ok(StepDoor {
            client: DoorClient::new(url),
            address,
        })
    }

    /// **Read one stored version as the person promoting**:
    /// `std.deployment.versionSource` in the step before's own `space`,
    /// with `bearer`. The answer's first row.
    pub async fn version_source(
        &self,
        space: &str,
        bearer: &str,
        version: &str,
    ) -> Result<Value, StepDoorError> {
        let path =
            ordo_door_client::op_path(VERSION_SOURCE, &serde_json::json!({ "version": version }));
        let r = DoorRequest::get(path).bearer(bearer).space(space);
        self.first_row(r, read_secs(), max_answer_bytes()).await
    }

    /// **Ask production for a masked, sealed clone of one tenant**, as the
    /// person cloning: `std.deployment.cloneOut` in production's own
    /// `space`, with `bearer`. The answer's first row.
    pub async fn clone_out(
        &self,
        space: &str,
        bearer: &str,
        tenant: &str,
        env: &str,
        max: usize,
    ) -> Result<Value, StepDoorError> {
        let body = serde_json::json!({ "$space": space, "tenant": tenant, "env": env });
        let r = DoorRequest::post(format!("/op/{CLONE_OUT}"), &body)
            .bearer(bearer)
            .space(space);
        self.first_row(r, clone_secs(), max).await
    }

    /// **Read staging's signed rehearsals of one step** as the person
    /// accepting: `std.deployment.rehearsals` in staging's own `space`,
    /// with `bearer` (`crate::rehearsals`, §3.2). The answer's first row.
    pub async fn rehearsals(
        &self,
        space: &str,
        bearer: &str,
        from: &str,
        to: &str,
    ) -> Result<Value, StepDoorError> {
        let path =
            ordo_door_client::op_path(REHEARSALS, &serde_json::json!({ "from": from, "to": to }));
        let r = DoorRequest::get(path).bearer(bearer).space(space);
        self.first_row(r, read_secs(), max_answer_bytes()).await
    }

    /// **Whether the step before answers at all**: `GET /health/live`, no
    /// sign-in. The status when it answers below 500. An error when it
    /// cannot be reached in [`read_secs`], or answers 500 or more.
    /// Break-glass (`crate::rehearsals`, §3.2 item 6) runs only when staging
    /// is down.
    pub async fn live(&self) -> Result<u16, StepDoorError> {
        let r = DoorRequest::get("/health/live").timeout(Duration::from_secs(read_secs()));
        match self.client.send(r).await {
            Ok(_) => Ok(200),
            Err(e) => match e.status() {
                Some(status) if status < 500 => Ok(status),
                _ => Err(self.door(e)),
            },
        }
    }

    /// The address as recorded.
    pub fn address(&self) -> &str {
        &self.address
    }

    fn door(&self, error: DoorError) -> StepDoorError {
        StepDoorError::Door {
            address: self.address.clone(),
            error: Box::new(error),
        }
    }

    async fn first_row(
        &self,
        r: DoorRequest<'_>,
        secs: u64,
        max: usize,
    ) -> Result<Value, StepDoorError> {
        let answer = self
            .client
            .clone()
            .with_max_answer(max)
            .send(r.timeout(Duration::from_secs(secs)))
            .await
            .map_err(|e| self.door(e))?;
        answer["rows"]
            .as_array()
            .and_then(|r| r.first())
            .cloned()
            .ok_or_else(|| StepDoorError::Answer {
                address: self.address.clone(),
                why: "no row".to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_reaches_loopback_alone_unless_allowed() {
        assert!(StepDoor::parse("http://127.0.0.1:4000", false).is_ok());
        assert!(StepDoor::parse("http://localhost:4000/", false).is_ok());
        assert!(StepDoor::parse("https://dev.example.com", false).is_ok());
        let e = StepDoor::parse("http://dev.internal:4000", false).unwrap_err();
        assert!(e.to_string().contains(PLAIN_HTTP_ENV), "{e}");
        assert!(StepDoor::parse("http://dev.internal:4000", true).is_ok());
        let e = StepDoor::parse("dev.example.com", false).unwrap_err();
        assert!(e.to_string().contains("https://host"), "{e}");
        assert!(!e.retryable());
    }

    #[test]
    fn a_failure_keeps_the_door_error_and_says_what_to_do() {
        let door = StepDoor::parse("https://staging.example.com", false).unwrap();
        let e = door.door(DoorError::Refused {
            status: 403,
            code: "access_denied".into(),
            message: "not an admin".into(),
            setting: None,
            retry: None,
        });
        assert!(!e.retryable());
        assert_eq!(
            e.door_error().and_then(|d| d.door_code()),
            Some("access_denied")
        );
        assert!(
            e.to_string()
                .contains("refused your sign-in (403: not an admin)"),
            "{e}"
        );
        let e = door.door(DoorError::Busy {
            status: 503,
            retry_after: Some(Duration::from_secs(3)),
            code: "server_busy".into(),
            message: "busy".into(),
            setting: None,
            retry: None,
        });
        assert!(e.retryable());
        assert_eq!(
            e.door_error().and_then(DoorError::retry_after),
            Some(Duration::from_secs(3))
        );
        assert!(
            e.to_string().contains("could not be reached (503: busy)"),
            "{e}"
        );
    }
}
