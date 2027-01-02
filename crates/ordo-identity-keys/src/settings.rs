//! Where a door and a console reach the identity service, and what its tokens
//! must say: the settings both read, under the same names, so the one image
//! sets them once.

use std::fmt;

use ordo_door_client::DoorUrl;
use ordo_identity::deployment_token;
use ordo_identity::origin::Origin;

/// Where the reader reaches the identity service.
pub const URL_ENV: &str = "ORDO_IDENTITY_URL";
/// The `iss` it expects: the service's public origin.
pub const ISSUER_ENV: &str = "ORDO_IDENTITY_ORIGIN";
/// The handle the service names in `aud`.
pub const DEPLOYMENT_ENV: &str = "ORDO_IDENTITY_DEPLOYMENT";
/// `on` lets [`URL_ENV`] be plain `http://` to a host that is not loopback.
pub const PLAIN_HTTP_ENV: &str = "ORDO_IDENTITY_PLAIN_HTTP";

/// A setting that is missing or wrong, and what to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRefused {
    pub setting: &'static str,
    pub problem: String,
    pub fix: String,
}

impl fmt::Display for SettingRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. {}", self.problem, self.fix)
    }
}

/// Read [`URL_ENV`]'s `text`. `who` reads it, as in "the door"; `plain_ok` is
/// [`PLAIN_HTTP_ENV`].
pub fn service_url(text: &str, plain_ok: bool, who: &str) -> Result<DoorUrl, SettingRefused> {
    let refused = |problem, fix| SettingRefused {
        setting: URL_ENV,
        problem,
        fix,
    };
    let url = DoorUrl::parse(text).map_err(|e| {
        refused(
            format!("is `{text}`, which {}", e.why()),
            format!(
                "Set {URL_ENV} to where {who} reaches the identity service, such as \
                 http://127.0.0.1:8082 in the one image"
            ),
        )
    })?;
    if url.plain_to_remote() && !plain_ok {
        return Err(refused(
            format!(
                "is `{text}`: plain http:// to a host that is not loopback would let anyone \
                 on the way swap the keys {who} trusts"
            ),
            format!(
                "Use https://, or set {PLAIN_HTTP_ENV}=on if {who} and the identity service \
                 share a private network you trust"
            ),
        ));
    }
    Ok(url)
}

/// Where `who` reaches the identity service: [`URL_ENV`] and
/// [`PLAIN_HTTP_ENV`], through `get`. `Ok(None)` when the first is unset.
pub fn service_url_from(
    get: &dyn Fn(&str) -> Option<String>,
    who: &str,
) -> Result<Option<DoorUrl>, SettingRefused> {
    let Some(url_text) = set(get, URL_ENV) else {
        return Ok(None);
    };
    // The one on/off reader (AGENTS.md rule 9).
    let plain_ok =
        ordo_env::switch_from(set(get, PLAIN_HTTP_ENV).as_deref(), false).map_err(|e| {
            SettingRefused {
                setting: PLAIN_HTTP_ENV,
                problem: "is not on or off".into(),
                fix: format!("{PLAIN_HTTP_ENV}: {e}"),
            }
        })?;
    service_url(&url_text, plain_ok, who).map(Some)
}

/// A setting's value, when it says something.
fn set(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// What it takes to verify the identity service's tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySettings {
    pub url: DoorUrl,
    /// The `iss` every token must carry, as the service writes it.
    pub issuer: String,
    /// `ordo-deployment:<handle>`.
    pub audience: String,
}

impl IdentitySettings {
    /// From the environment, through `get`. `Ok(None)` when [`URL_ENV`] is
    /// unset. `handle` is the deployment's when [`DEPLOYMENT_ENV`] is unset.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
        who: &str,
        handle: &str,
    ) -> Result<Option<IdentitySettings>, SettingRefused> {
        let Some(url) = service_url_from(get, who)? else {
            return Ok(None);
        };
        let issuer_text = set(get, ISSUER_ENV).ok_or_else(|| SettingRefused {
            setting: ISSUER_ENV,
            problem: format!("is unset, and {URL_ENV} is set"),
            fix: format!(
                "Set {ISSUER_ENV} to the identity service's public origin, the same value the \
                 service has, such as https://console.example.com:8082. People sign in there, \
                 and its tokens name it in `iss`"
            ),
        })?;
        let issuer = Origin::parse(&issuer_text).ok_or_else(|| SettingRefused {
            setting: ISSUER_ENV,
            problem: format!("is `{issuer_text}`, which is not scheme://host[:port]"),
            fix: format!(
                "Set {ISSUER_ENV} to the identity service's public origin, such as \
                 https://console.example.com:8082"
            ),
        })?;
        let named = set(get, DEPLOYMENT_ENV).unwrap_or_else(|| handle.to_string());
        if !valid_handle(&named) {
            return Err(SettingRefused {
                setting: DEPLOYMENT_ENV,
                problem: format!("is `{named}`, which is not a deployment handle"),
                fix: format!(
                    "Set {DEPLOYMENT_ENV} to the handle the identity service knows this \
                     deployment by (lowercase letters, digits and dashes, at most 63), or unset \
                     it for `{handle}`"
                ),
            });
        }
        Ok(Some(IdentitySettings {
            url,
            issuer: issuer.to_string(),
            audience: deployment_token::audience(&named),
        }))
    }
}

fn valid_handle(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 63
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
