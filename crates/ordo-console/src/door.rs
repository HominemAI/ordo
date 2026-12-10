//! The console's one client to the deployment's door (AGENTS.md rule 9,
//! `plan-console.md` 3 and 8).
//!
//! The client and its error live in `ordo-door-client`, shared with the
//! CLI, the step door and the peer client (owner 2026-12-05). This module
//! reads the console's settings into it.
//!
//! Every call the console makes to the deployment goes through
//! [`DoorClient`], over the door's own HTTP API: the sign-in routes and
//! `/op/<name>`. Every failure is one [`DoorError`], which keeps its cause
//! and says what a caller can do through [`DoorError::class`]: retry when
//! the deployment is busy or not answering, stop when it refused. The
//! console's edge (`crate::error`) turns it into an HTTP answer in one
//! place.
//!
//! The console never opens the deployment's database. This client is the
//! only way it reaches the deployment's state, and `tests/door_scan.rs`
//! fails if a socket to it is opened anywhere else.
//!
//! # Plain HTTP
//!
//! The console key session and the owner's relayed passkey assertion cross
//! this link, so `http://` is taken only to a loopback address, which is
//! what the one image uses. Any other `http://` address is refused at boot
//! naming `ORDO_CONSOLE_DOOR_URL`, unless the deployment owner sets
//! `ORDO_CONSOLE_DOOR_PLAIN_HTTP=on` for a private network they trust.

use crate::config::{DOOR_PLAIN_HTTP_ENV, DOOR_URL_ENV};
use crate::error::ConsoleError;

pub use ordo_door_client::{
    encode, DoorClient, DoorError, CALL_TIMEOUT, MAX_ANSWER_BYTES, SPACE_HEADER,
};

/// How long an op that changes the deployment's program may take: an apply
/// waits up to 30 seconds for another apply's lock, then runs its schema
/// changes. Only [`DoorClient::op_within`] callers use it.
pub const DEPLOY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

impl From<DoorError> for ConsoleError {
    fn from(e: DoorError) -> ConsoleError {
        ConsoleError::Door(e)
    }
}

/// Where the door is, as the console reads `ORDO_CONSOLE_DOOR_URL`.
pub type DoorUrl = ordo_door_client::DoorUrl;

/// Read `ORDO_CONSOLE_DOOR_URL`. `plain_ok` is
/// `ORDO_CONSOLE_DOOR_PLAIN_HTTP=on`.
pub fn parse_door_url(text: &str, plain_ok: bool) -> Result<DoorUrl, ConsoleError> {
    let url = DoorUrl::parse(text).map_err(|e| {
        ConsoleError::setting(
            DOOR_URL_ENV,
            format!("is `{text}`, which {}", e.why()),
            format!(
                "Set {DOOR_URL_ENV} to the deployment's address, such as \
                 http://127.0.0.1:8080 in the one image or https://app.example.com"
            ),
        )
    })?;
    if url.plain_to_remote() && !plain_ok {
        return Err(ConsoleError::setting(
            DOOR_URL_ENV,
            format!(
                "is `{text}`: plain http:// to an address that is not loopback would \
                 carry the console key's session and the owner's touch unencrypted"
            ),
            format!(
                "Use https://, or set {DOOR_PLAIN_HTTP_ENV}=on if the console and the \
                 deployment share a private network you trust"
            ),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_taken_only_to_loopback_unless_opted_in() {
        let u = parse_door_url("http://127.0.0.1:8080", false).unwrap();
        assert_eq!(
            (u.https, u.host.as_str(), u.port),
            (false, "127.0.0.1", 8080)
        );
        assert!(parse_door_url("http://localhost:8080/", false).is_ok());
        assert!(parse_door_url("http://[::1]:8080", false).is_ok());
        let e = parse_door_url("http://ordo-host:8080", false).unwrap_err();
        assert_eq!(e.setting_name(), Some(DOOR_URL_ENV));
        assert!(e.to_string().contains(DOOR_PLAIN_HTTP_ENV), "{e}");
        assert!(parse_door_url("http://ordo-host:8080", true).is_ok());
        let s = parse_door_url("https://app.example.com/door", false).unwrap();
        assert_eq!((s.port, s.prefix.as_str()), (443, "/door"));
        for bad in [
            "ftp://x",
            "https://",
            "https://u@h",
            "https://h:port",
            "https://h/?q",
        ] {
            assert!(parse_door_url(bad, false).is_err(), "{bad}");
        }
    }
}
