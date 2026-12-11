//! Where this deployment stands with Ordo's identity service, for calls
//! between deployments (`plan-federation-grants.md` 3, step G3): the
//! settings the granter's door (`peer_door` in the host), the client and
//! the peer reads all read. Pure: it reads settings, and a refusal names
//! the ones that fix it.

use std::sync::Arc;

use ordo_identity::peer_token;

use crate::consumer_grants;
use ordo_signin::identity_keys::{DEFAULT_DEPLOYMENT, DEPLOYMENT_ENV, ISSUER_ENV};

/// The most tokens the door remembers at once:
/// `ORDO_PEER_DOOR_MAX_TOKENS`. A token lives `ORDO_IDENTITY_PEER_TOKEN_SECS`
/// (300 by default). Only tokens the identity service signed are
/// remembered; at the cap the door forgets the expired ones, then one
/// refusal, then the admission that ends soonest, never all at once.
pub const MAX_TOKENS_ENV: &str = "ORDO_PEER_DOOR_MAX_TOKENS";
/// [`MAX_TOKENS_ENV`]'s default.
pub const DEFAULT_MAX_TOKENS: u64 = 4096;
/// How a setting is read: the process environment, or a test's map.
pub type Settings = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How far a granter's clock may sit behind the service's, for `iat`, in
/// seconds: `ORDO_PEER_DOOR_LEEWAY_SECS`.
pub const LEEWAY_SECS_ENV: &str = "ORDO_PEER_DOOR_LEEWAY_SECS";
/// [`LEEWAY_SECS_ENV`]'s default.
pub const DEFAULT_LEEWAY_SECS: u64 = 30;
/// The longest chain of deployments a token this door takes may carry, the
/// consumer included: `ORDO_PEER_MAX_CHAIN`.
pub const MAX_CHAIN_ENV: &str = "ORDO_PEER_MAX_CHAIN";

/// Where this deployment stands with the identity service, for peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSettings {
    /// This deployment's handle at the service (`ORDO_IDENTITY_DEPLOYMENT`).
    pub handle: String,
    /// `ordo-peer:<handle>`.
    pub audience: String,
    /// The issuer of [`Self::connection`], without a trailing `/`.
    pub issuer: String,
    /// The sign-in connection to Ordo's identity service: people are
    /// `oidc:<connection>:<sub>`, as a direct sign-in makes them.
    pub connection: String,
    /// [`MAX_TOKENS_ENV`].
    pub max_tokens: usize,
    /// [`LEEWAY_SECS_ENV`].
    pub leeway_secs: u64,
    /// [`MAX_CHAIN_ENV`].
    pub max_chain: usize,
}

impl PeerSettings {
    /// Read the settings. `Err` says why the door takes no calls from
    /// other deployments, naming the settings that fix it.
    pub fn from_vars(var: &dyn Fn(&str) -> Option<String>) -> Result<PeerSettings, String> {
        let methods = var("ORDO_AUTH_METHODS").unwrap_or_default();
        let found: Vec<String> = methods
            .split([',', ' '])
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .filter(|m| consumer_grants::provider_is_identity_service(m, var).is_ok())
            .map(str::to_string)
            .collect();
        let connection = match found.as_slice() {
            [one] => one.clone(),
            [] => {
                return Err(format!(
                    "this deployment takes no calls from other deployments: no sign-in \
                     connection in ORDO_AUTH_METHODS is Ordo's identity service. Fix: add an \
                     OIDC connection <name> with ORDO_AUTH_<NAME>_KIND=oidc and \
                     ORDO_AUTH_<NAME>_ISSUER set to {ISSUER_ENV}"
                ))
            }
            many => {
                return Err(format!(
                    "this deployment takes no calls from other deployments: {} sign-in \
                     connections are Ordo's identity service ({}), so a person's name here is \
                     not one. Fix: keep one",
                    many.len(),
                    many.join(", ")
                ))
            }
        };
        let issuer = var(&format!(
            "{}ISSUER",
            ordo_signin::federation::prefix(&connection)
        ))
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
        let handle = var(DEPLOYMENT_ENV)
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| DEFAULT_DEPLOYMENT.to_string());
        let whole = |name, default, min, max| {
            crate::peer_client::whole_setting(var, name, default, min, max).map_err(|why| {
                format!("this deployment takes no calls from other deployments: {why}")
            })
        };
        Ok(PeerSettings {
            audience: peer_token::audience(&handle),
            handle,
            issuer,
            connection,
            max_tokens: whole(MAX_TOKENS_ENV, DEFAULT_MAX_TOKENS, 16, 10_000_000)? as usize,
            leeway_secs: whole(LEEWAY_SECS_ENV, DEFAULT_LEEWAY_SECS, 0, 600)?,
            max_chain: whole(MAX_CHAIN_ENV, peer_token::DEFAULT_MAX_CHAIN as u64, 1, 64)? as usize,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn the_settings_find_the_one_connection_to_the_identity_service() {
        let s = PeerSettings::from_vars(&env(&[
            ("ORDO_AUTH_METHODS", "passkey, ids"),
            ("ORDO_AUTH_IDS_KIND", "oidc"),
            ("ORDO_AUTH_IDS_ISSUER", "https://ids.example/"),
            ("ORDO_IDENTITY_ORIGIN", "https://ids.example"),
            ("ORDO_IDENTITY_DEPLOYMENT", "notes"),
        ]))
        .unwrap();
        assert_eq!(s.connection, "ids");
        assert_eq!(s.issuer, "https://ids.example");
        assert_eq!(s.audience, "ordo-peer:notes");

        let none = PeerSettings::from_vars(&env(&[("ORDO_AUTH_METHODS", "passkey")]));
        assert!(none.unwrap_err().contains("ORDO_AUTH_<NAME>_KIND=oidc"));
    }
}
