//! The identity service's settings, read once at boot
//! (`plan-identity-service.md` 2.3, with the owner's answers of section 10).
//! No I/O but reading a `_FILE` setting, so every refusal happens before the
//! first dial, and every refusal names the setting and the value to set.
//!
//! Read from a lookup function rather than the process environment, so a
//! test hands in the variables it means.

use std::net::SocketAddr;
use std::path::PathBuf;

use ordo_identity::origin::Origin;
use ordo_pool::dburl::{follow_password, parse_database_url, same_database, DatabaseUrlError};
use ordo_pool::PoolConfig;

use crate::error::IdentityError;
use crate::throttle::{Cidr, Proxy};

pub const LISTEN_ENV: &str = "ORDO_IDENTITY_LISTEN";
pub const ORIGIN_ENV: &str = "ORDO_IDENTITY_ORIGIN";
/// Where browsers reach the service under its origin, such as `/identity`
/// when the console passes it through on the console's own origin (board,
/// `upgrading-with-an-old-compose-file`, ask 1). Empty is the root. The
/// service answers at the root as well, for the door and the console on
/// loopback.
pub const BASE_PATH_ENV: &str = "ORDO_IDENTITY_BASE_PATH";
pub const RP_ID_ENV: &str = "ORDO_IDENTITY_RP_ID";
pub const DATABASE_URL_ENV: &str = "ORDO_IDENTITY_DATABASE_URL";
pub const DATABASE_URL_FILE_ENV: &str = "ORDO_IDENTITY_DATABASE_URL_FILE";
pub const DATABASE_POOL_ENV: &str = "ORDO_IDENTITY_DATABASE_POOL_SIZE";
/// Opt-in, `false` by default (owner, 2026-10-30: "Database needs to be
/// explicit, or there is an optional ENV / setting that enables using the
/// same db server"). `true`: with no [`DATABASE_URL_ENV`], the service makes
/// its own database beside the console's, on the console's Postgres
/// server, with the console's role, at first start. `false`: no database
/// named refuses the boot.
pub const DATABASE_BESIDE_CONSOLE_ENV: &str = "ORDO_IDENTITY_SHARE_CONSOLE_DB_SERVER";
/// The database the service makes beside the console's.
pub const BESIDE_CONSOLE_DB: &str = "ordo_identity";
pub const KEY_FILE_ENV: &str = "ORDO_IDENTITY_KEY_FILE";
/// The service's volume: its key file by default, and the first invite.
pub const DATA_DIR_ENV: &str = "ORDO_IDENTITY_DATA_DIR";
pub const CLIENT_ORIGINS_ENV: &str = "ORDO_IDENTITY_CLIENT_ORIGINS";
pub const DEPLOYMENT_ENV: &str = "ORDO_IDENTITY_DEPLOYMENT";
pub const PROVISIONER_KEY_ENV: &str = "ORDO_IDENTITY_PROVISIONER_KEY";
pub const INVITE_DAYS_ENV: &str = "ORDO_IDENTITY_INVITE_DAYS";
pub const TOKEN_SECS_ENV: &str = "ORDO_IDENTITY_TOKEN_SECS";
/// How long a token one deployment holds for another lives (G2).
pub const PEER_TOKEN_SECS_ENV: &str = "ORDO_IDENTITY_PEER_TOKEN_SECS";
/// The longest a grantee's client assertion may live (G2).
pub const CLIENT_ASSERTION_SECS_ENV: &str = "ORDO_IDENTITY_CLIENT_ASSERTION_SECS";
/// Env name of [`CLOCK_LEEWAY_SECS`].
pub const CLOCK_LEEWAY_SECS_ENV: &str = "ORDO_IDENTITY_CLOCK_LEEWAY_SECS";
/// The longest chain of deployments a peer token may carry (G5b).
pub const PEER_MAX_CHAIN_ENV: &str = "ORDO_IDENTITY_PEER_MAX_CHAIN";
/// How long a grantee key a rotation replaced stays accepted (G9).
pub const GRANTEE_KEY_OVERLAP_SECS_ENV: &str = "ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS";
/// [`GRANTEE_KEY_OVERLAP_SECS_ENV`] as it was named before "consumer" became
/// "grantee" (owner, 2026-12-12), still read when the new name is unset.
pub const OLD_GRANTEE_KEY_OVERLAP_SECS_ENV: &str = "ORDO_IDENTITY_CONSUMER_KEY_OVERLAP_SECS";
pub const SESSION_IDLE_ENV: &str = "ORDO_IDENTITY_SESSION_IDLE_HOURS";
pub const SESSION_MAX_ENV: &str = "ORDO_IDENTITY_SESSION_MAX_HOURS";
pub const GUESSES_PER_ADDRESS_ENV: &str = "ORDO_IDENTITY_GUESSES_PER_ADDRESS";
pub const GUESSES_SHARED_ENV: &str = "ORDO_IDENTITY_GUESSES_SHARED";
/// Open sign-up calls one address may make per minute (`throttle`).
pub const SIGN_UPS_PER_ADDRESS_ENV: &str = "ORDO_IDENTITY_SIGN_UPS_PER_ADDRESS";
/// OIDC codes one browser session may get per minute (`throttle`).
pub const AUTHORIZE_PER_SESSION_ENV: &str = "ORDO_IDENTITY_AUTHORIZE_PER_SESSION";
/// The door's proxy-mode settings, read the same way (`ordo-host` `proxy.rs`).
pub const PROXY_HEADER_ENV: &str = "ORDO_PROXY_HEADER";
pub const PROXY_TRUSTED_ENV: &str = "ORDO_PROXY_TRUSTED";
pub const KEY_ROTATE_DAYS_ENV: &str = "ORDO_IDENTITY_KEY_ROTATE_DAYS";
/// Env name of [`KEY_REREAD_SECS`].
pub const KEY_REREAD_SECS_ENV: &str = "ORDO_IDENTITY_KEY_REREAD_SECS";

/// How old a running service's last good read of its signing keys may be
/// before it stops publishing and signing ([`KEY_MAX_AGE_SECS`]).
pub const KEY_MAX_AGE_SECS_ENV: &str = "ORDO_IDENTITY_KEY_MAX_AGE_SECS";

/// The console's own database setting: boot refuses to share it, and
/// [`DATABASE_BESIDE_CONSOLE_ENV`] makes the service's own on its server.
pub const CONSOLE_DATABASE_URL_ENV: &str = "ORDO_CONSOLE_DATABASE_URL";
pub const CONSOLE_DATABASE_URL_FILE_ENV: &str = "ORDO_CONSOLE_DATABASE_URL_FILE";
/// The deployment's own database settings: boot refuses to share it.
pub const DEPLOYMENT_PG_HOST_ENV: &str = "ORDO_PG_HOST";
pub const DEPLOYMENT_PG_PORT_ENV: &str = "ORDO_PG_PORT";
pub const DEPLOYMENT_PG_DB_ENV: &str = "ORDO_PG_DB";

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8082";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/ordo-identity";
/// The console's `DEFAULT_DEPLOYMENT`.
pub const DEFAULT_DEPLOYMENT: &str = "main";
pub const DEFAULT_POOL_SIZE: usize = 4;

/// A whole-number setting: its default and its range (Q9).
#[derive(Debug, Clone, Copy)]
pub struct Range {
    pub default: u64,
    pub min: u64,
    pub max: u64,
    pub unit: &'static str,
}

pub const INVITE_DAYS: Range = Range {
    default: 7,
    min: 1,
    max: 30,
    unit: "days",
};
pub const TOKEN_SECS: Range = Range {
    default: 600,
    min: 60,
    max: 3600,
    unit: "seconds",
};
/// A token one deployment holds to call another, on behalf of a person or
/// as itself (`plan-federation-grants.md` 5). Short: the grantee asks
/// again for each burst of calls.
pub const PEER_TOKEN_SECS: Range = Range {
    default: 300,
    min: 30,
    max: 3600,
    unit: "seconds",
};
/// The longest chain of deployments one call may pass through, the
/// grantee that asks last included. A longer one is refused at the token
/// endpoint, naming [`PEER_MAX_CHAIN_ENV`].
pub const PEER_MAX_CHAIN: Range = Range {
    default: ordo_identity::peer_token::DEFAULT_MAX_CHAIN as u64,
    min: 2,
    max: 64,
    unit: "deployments",
};
/// The longest from now a client assertion's `exp` may be. A grantee
/// signs one just before it asks, so a short window is enough; each `jti`
/// is kept until then to refuse it a second time.
pub const CLIENT_ASSERTION_SECS: Range = Range {
    default: 120,
    min: 10,
    max: 600,
    unit: "seconds",
};
/// How far a grantee's clock may run ahead of this service's. A statement
/// it signs may carry an `iat` and an `exp` this far later than allowed.
pub const CLOCK_LEEWAY_SECS: Range = Range {
    default: 30,
    min: 0,
    max: 300,
    unit: "seconds",
};
/// How long the grantee key a rotation replaced stays accepted beside the
/// new one. Long enough for every node of the grantee to take the new key
/// up (they do within a minute); the rotation may ask for less, never more.
pub const GRANTEE_KEY_OVERLAP_SECS: Range = Range {
    default: 3600,
    min: 1,
    max: 604_800,
    unit: "seconds",
};
/// 7 days. The owner expects 24 or 12 to be common, so the unit is hours.
pub const SESSION_IDLE_HOURS: Range = Range {
    default: 168,
    min: 1,
    max: 720,
    unit: "hours",
};
/// 30 days, measured from sign-in; never below the idle value.
pub const SESSION_MAX_HOURS: Range = Range {
    default: 720,
    min: 1,
    max: 2160,
    unit: "hours",
};
/// Tries of one kind of secret one address may make per minute.
pub const GUESSES_PER_ADDRESS: Range = Range {
    default: 30,
    min: 1,
    max: 100_000,
    unit: "tries per minute",
};
/// Tries of one kind everyone together may make per minute: 20 times the
/// per-address default. It only stops a flood.
pub const GUESSES_SHARED: Range = Range {
    default: 600,
    min: 1,
    max: 10_000_000,
    unit: "tries per minute",
};

/// Open sign-up calls one address may make per minute. Each account takes
/// 2 (begin and finish), so the default is 5 accounts a minute from one
/// address. Everyone together shares [`GUESSES_SHARED`].
pub const SIGN_UPS_PER_ADDRESS: Range = Range {
    default: 10,
    min: 1,
    max: 100_000,
    unit: "calls per minute",
};

/// OIDC authorizations one browser session may have answered with a code
/// per minute. A real sign-in takes 1; each makes a short-lived code row.
pub const AUTHORIZE_PER_SESSION: Range = Range {
    default: 20,
    min: 1,
    max: 10_000,
    unit: "codes per minute",
};

/// The guessing limits (`throttle`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub per_address: u64,
    pub shared: u64,
    /// Open sign-up's own per-address limit; the ceiling is `shared`.
    pub sign_ups_per_address: u64,
    /// OIDC codes per browser session per minute; no shared ceiling.
    pub authorize_per_session: u64,
}

/// 0 turns scheduled rotation off; `rotate-keys` still works.
pub const KEY_ROTATE_DAYS: Range = Range {
    default: 90,
    min: 0,
    max: 365,
    unit: "days",
};

/// How often a running service reads its signing keys from the database
/// again, whatever it was told. Floor 1: it is a query. Cap 5 minutes: for as
/// long as this, a replica that missed the notice goes on signing with a key
/// `rotate-keys --now` retired, and a scheduled key must be published by every
/// replica well before it signs.
pub const KEY_REREAD_SECS: Range = Range {
    default: 30,
    min: 1,
    max: 300,
    unit: "seconds",
};
/// How old the last good read of the signing keys may be before the service
/// stops publishing them and signing with them. 0 is no limit. Unset, 3 times
/// [`KEY_REREAD_SECS`] and at least 10. Otherwise at least twice that, checked
/// at boot, so that one failed read stops nothing. Cap an hour: for as long as
/// this, a replica cut off from the database publishes a key that
/// `rotate-keys --now` retired.
pub const KEY_MAX_AGE_SECS: Range = Range {
    default: 90,
    min: 0,
    max: 3600,
    unit: "seconds",
};

// The slowest replica publishes a scheduled key, and the slowest verifier
// reads it there, before the key signs.
const _: () = assert!(
    KEY_REREAD_SECS.max + ordo_identity::deployment_token::KEY_SET_REFRESH_SECS
        < crate::keys::ACTIVATE_AFTER_SECS
);

/// Everything the service reads at boot.
#[derive(Clone, Debug)]
pub struct IdentityConfig {
    pub database: PoolConfig,
    /// The console's database, when [`IdentityConfig::database`] was made
    /// from it ([`DATABASE_BESIDE_CONSOLE_ENV`]): the service creates its
    /// own database on that server before it opens it.
    pub create_beside: Option<PoolConfig>,
    pub listen: SocketAddr,
    /// `ORDO_IDENTITY_ORIGIN`, as written once checked: the token's `iss`.
    pub origin: String,
    /// [`BASE_PATH_ENV`], checked: empty, or `/` and plain segments.
    pub base_path: String,
    pub rp_id: String,
    pub data_dir: PathBuf,
    pub key_file: PathBuf,
    /// Pages that may ask for a token from a browser, with credentials.
    pub client_origins: Vec<Origin>,
    /// The deployment handle tokens name in `aud`.
    pub deployment: String,
    /// The provisioning service's Ed25519 public key (5.1).
    pub provisioner_key: Option<[u8; 32]>,
    pub invite_days: u64,
    pub token_secs: u64,
    /// [`PEER_TOKEN_SECS_ENV`].
    pub peer_token_secs: u64,
    /// [`CLIENT_ASSERTION_SECS_ENV`].
    pub client_assertion_secs: u64,
    /// [`CLOCK_LEEWAY_SECS_ENV`].
    pub clock_leeway_secs: u64,
    /// [`PEER_MAX_CHAIN_ENV`].
    pub peer_max_chain: u64,
    /// [`GRANTEE_KEY_OVERLAP_SECS_ENV`].
    pub grantee_key_overlap_secs: u64,
    pub session_idle_hours: u64,
    pub session_max_hours: u64,
    pub key_rotate_days: u64,
    /// [`KEY_REREAD_SECS_ENV`].
    pub key_reread_secs: u64,
    /// [`KEY_MAX_AGE_SECS_ENV`]; 0 is no limit.
    pub key_max_age_secs: u64,
    pub limits: Limits,
    /// Proxy mode; `None` is off and the socket's address is the visitor's.
    pub proxy: Option<Proxy>,
}

impl IdentityConfig {
    /// From the process environment.
    pub fn from_env() -> Result<IdentityConfig, IdentityError> {
        use ordo_egress::tls;
        let bad = |name, problem: String| {
            IdentityError::setting(name, problem, format!("Correct {name}, or unset it"))
        };
        tls::install(ordo_env::text(tls::KEY_EXCHANGE_ENV).as_deref())
            .map_err(|e| bad(tls::KEY_EXCHANGE_ENV, e))?;
        IdentityConfig::from_vars(&|k| std::env::var(k).ok())
    }

    /// From any lookup.
    pub fn from_vars(
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Result<IdentityConfig, IdentityError> {
        let pool_size = pool_size(get)?;
        let own = database_setting(
            get,
            DATABASE_URL_ENV,
            DATABASE_URL_FILE_ENV,
            pool_size,
            "postgres://ordo_identity@db.internal:5432/ordo_identity",
        )?;
        let console = database_setting(
            get,
            CONSOLE_DATABASE_URL_ENV,
            CONSOLE_DATABASE_URL_FILE_ENV,
            1,
            "postgres://ordo_console@db.internal:5432/ordo_console",
        );
        // The one on/off reader (AGENTS.md rule 9).
        let beside = ordo_env::switch_from(get(DATABASE_BESIDE_CONSOLE_ENV).as_deref(), false)
            .map_err(|e| {
                IdentityError::setting(
                    DATABASE_BESIDE_CONSOLE_ENV,
                    "is not on or off".to_string(),
                    format!("{DATABASE_BESIDE_CONSOLE_ENV}: {e}"),
                )
            })?;
        // Opted in: the service makes its own database beside the console's,
        // with the console's role, on the console's server. Only then must
        // the console's setting be readable.
        let console = if beside && own.is_none() {
            console?
        } else {
            console.ok().flatten()
        };
        let (database, create_beside) = match (own, &console) {
            (Some(db), _) => (db, None),
            (None, Some(console)) if beside => (
                PoolConfig {
                    db: BESIDE_CONSOLE_DB.to_string(),
                    size: pool_size,
                    ..console.clone()
                },
                Some(console.clone()),
            ),
            (None, _) => {
                return Err(IdentityError::setting(
                    DATABASE_URL_ENV,
                    "is not set, and the identity service has no default database",
                    format!(
                        "Set {DATABASE_URL_ENV} (or {DATABASE_URL_FILE_ENV}, the file form) to a \
                         database of the identity service's own, for example \
                         postgres://ordo_identity@db.internal:5432/ordo_identity, or set \
                         {DATABASE_BESIDE_CONSOLE_ENV}=true (with {CONSOLE_DATABASE_URL_ENV}) so \
                         the service makes {BESIDE_CONSOLE_DB} on the console's database server"
                    ),
                ))
            }
        };
        refuse_shared_database(&database, console.as_ref(), get)?;
        // The one this service dials. The console's own setting is refused
        // by the console.
        database
            .check_tls(get)
            .map_err(|e| IdentityError::setting(e.name, e.detail, format!("Correct {}", e.name)))?;

        let origin_text = get(ORIGIN_ENV)
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .ok_or_else(|| {
                IdentityError::setting(
                    ORIGIN_ENV,
                    "is not set, and passkeys and the token's issuer are bound to the address \
                     people open the identity service at",
                    format!(
                        "Set {ORIGIN_ENV} to that address, for example \
                         https://console.example.com:8082"
                    ),
                )
            })?;
        let origin = Origin::parse(&origin_text).ok_or_else(|| {
            IdentityError::setting(
                ORIGIN_ENV,
                format!("is `{origin_text}`, which is not scheme://host[:port]"),
                format!("Set {ORIGIN_ENV} to an origin such as https://console.example.com:8082"),
            )
        })?;
        // Over plain http the session cookie loses `Secure` and `__Host-`,
        // so only a loopback host (local development) may use it.
        if origin.scheme() == "http" && !origin.is_loopback() {
            return Err(IdentityError::setting(
                ORIGIN_ENV,
                format!(
                    "is `{origin_text}`, which is http:// on a host that is not loopback, and \
                     the session cookie would lose Secure and __Host-"
                ),
                format!(
                    "Set {ORIGIN_ENV} to an https:// origin (a TLS proxy in front of the \
                     service), or use http://localhost for local development"
                ),
            ));
        }
        let rp_id = get(RP_ID_ENV)
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| origin.host().to_string());
        refuse_origin_outside_rp_id(&origin, &rp_id)?;
        let base_text = get(BASE_PATH_ENV).unwrap_or_default();
        let base_path = ordo_identity::origin::base_path(&base_text).map_err(|why| {
            IdentityError::setting(
                BASE_PATH_ENV,
                format!("is `{base_text}`, and {why}"),
                format!(
                    "Set {BASE_PATH_ENV} to a path such as /identity, or unset it to serve at \
                     the root"
                ),
            )
        })?;

        let listen_text = get(LISTEN_ENV).unwrap_or_else(|| DEFAULT_LISTEN.to_string());
        let listen = listen_text.trim().parse::<SocketAddr>().map_err(|e| {
            IdentityError::setting_caused(
                LISTEN_ENV,
                format!("is `{listen_text}`, which is not an address and port"),
                format!(
                    "Set {LISTEN_ENV} to an address such as 0.0.0.0:8082, or unset it for \
                     {DEFAULT_LISTEN}"
                ),
                e,
            )
        })?;
        let data_dir = PathBuf::from(
            get(DATA_DIR_ENV)
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_DATA_DIR.into()),
        );
        let key_file = get(KEY_FILE_ENV)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("identity.key"));
        let client_origins = client_origins(get)?;
        let deployment = get(DEPLOYMENT_ENV)
            .map(|d| d.trim().to_string())
            .unwrap_or_else(|| DEFAULT_DEPLOYMENT.into());
        if !valid_handle(&deployment) {
            return Err(IdentityError::setting(
                DEPLOYMENT_ENV,
                format!("is `{deployment}`, which is not a deployment handle"),
                format!(
                    "Set {DEPLOYMENT_ENV} to lowercase letters, digits and dashes, at most 63, \
                     or unset it for `{DEFAULT_DEPLOYMENT}`"
                ),
            ));
        }
        let provisioner_key = provisioner_key(get)?;
        let session_idle_hours = whole(get, SESSION_IDLE_ENV, SESSION_IDLE_HOURS)?;
        let session_max_hours = whole(get, SESSION_MAX_ENV, SESSION_MAX_HOURS)?;
        if session_max_hours < session_idle_hours {
            return Err(IdentityError::setting(
                SESSION_MAX_ENV,
                format!(
                    "is {session_max_hours}, which is below {SESSION_IDLE_ENV} \
                     ({session_idle_hours}), and a session cannot end later for being unused \
                     than it ends anyway"
                ),
                format!(
                    "Set {SESSION_MAX_ENV} to {session_idle_hours} or more, or lower \
                     {SESSION_IDLE_ENV}"
                ),
            ));
        }
        let per_address = whole(get, GUESSES_PER_ADDRESS_ENV, GUESSES_PER_ADDRESS)?;
        let shared = whole(get, GUESSES_SHARED_ENV, GUESSES_SHARED)?;
        if shared < per_address {
            return Err(IdentityError::setting(
                GUESSES_SHARED_ENV,
                format!(
                    "is {shared}, which is below {GUESSES_PER_ADDRESS_ENV} ({per_address}), \
                     and the ceiling over everyone would refuse an address before its own \
                     limit"
                ),
                format!(
                    "Set {GUESSES_SHARED_ENV} to {per_address} or more (20 times it is \
                     typical), or lower {GUESSES_PER_ADDRESS_ENV}"
                ),
            ));
        }
        let sign_ups_per_address = whole(get, SIGN_UPS_PER_ADDRESS_ENV, SIGN_UPS_PER_ADDRESS)?;
        // Unset, it fits under a lowered ceiling rather than refuse a boot
        // that worked before the setting existed.
        let sign_ups_per_address = if get(SIGN_UPS_PER_ADDRESS_ENV).is_none() {
            sign_ups_per_address.min(shared)
        } else {
            sign_ups_per_address
        };
        if shared < sign_ups_per_address {
            return Err(IdentityError::setting(
                GUESSES_SHARED_ENV,
                format!(
                    "is {shared}, which is below {SIGN_UPS_PER_ADDRESS_ENV} \
                     ({sign_ups_per_address}), and the ceiling over everyone would refuse an \
                     address before its own limit"
                ),
                format!(
                    "Set {GUESSES_SHARED_ENV} to {sign_ups_per_address} or more, or lower \
                     {SIGN_UPS_PER_ADDRESS_ENV}"
                ),
            ));
        }
        let key_reread_secs = whole(get, KEY_REREAD_SECS_ENV, KEY_REREAD_SECS)?;
        let key_max_age_secs = match get(KEY_MAX_AGE_SECS_ENV) {
            None => (3 * key_reread_secs).max(10),
            Some(_) => whole(get, KEY_MAX_AGE_SECS_ENV, KEY_MAX_AGE_SECS)?,
        };
        if key_max_age_secs != 0 && key_max_age_secs < 2 * key_reread_secs {
            return Err(IdentityError::setting(
                KEY_MAX_AGE_SECS_ENV,
                format!(
                    "is {key_max_age_secs}, which is below twice {KEY_REREAD_SECS_ENV} \
                     ({key_reread_secs}), and one failed read would stop sign-in"
                ),
                format!(
                    "Set {KEY_MAX_AGE_SECS_ENV} to {} or more, or to 0 for no limit, or lower \
                     {KEY_REREAD_SECS_ENV}",
                    2 * key_reread_secs
                ),
            ));
        }
        let proxy = proxy(get)?;
        Ok(IdentityConfig {
            database,
            create_beside,
            listen,
            origin: origin.to_string(),
            base_path,
            rp_id,
            data_dir,
            key_file,
            client_origins,
            deployment,
            provisioner_key,
            invite_days: whole(get, INVITE_DAYS_ENV, INVITE_DAYS)?,
            token_secs: whole(get, TOKEN_SECS_ENV, TOKEN_SECS)?,
            peer_token_secs: whole(get, PEER_TOKEN_SECS_ENV, PEER_TOKEN_SECS)?,
            client_assertion_secs: whole(get, CLIENT_ASSERTION_SECS_ENV, CLIENT_ASSERTION_SECS)?,
            clock_leeway_secs: whole(get, CLOCK_LEEWAY_SECS_ENV, CLOCK_LEEWAY_SECS)?,
            peer_max_chain: whole(get, PEER_MAX_CHAIN_ENV, PEER_MAX_CHAIN)?,
            grantee_key_overlap_secs: {
                let given = ordo_env::renamed(
                    GRANTEE_KEY_OVERLAP_SECS_ENV,
                    OLD_GRANTEE_KEY_OVERLAP_SECS_ENV,
                    get,
                )
                .map_err(|both| {
                    IdentityError::setting(
                        OLD_GRANTEE_KEY_OVERLAP_SECS_ENV,
                        both.to_string(),
                        format!("Unset {OLD_GRANTEE_KEY_OVERLAP_SECS_ENV}"),
                    )
                })?;
                let read = |k: &str| {
                    if k == GRANTEE_KEY_OVERLAP_SECS_ENV {
                        given.clone()
                    } else {
                        get(k)
                    }
                };
                whole(
                    &read,
                    GRANTEE_KEY_OVERLAP_SECS_ENV,
                    GRANTEE_KEY_OVERLAP_SECS,
                )?
            },
            session_idle_hours,
            session_max_hours,
            key_rotate_days: whole(get, KEY_ROTATE_DAYS_ENV, KEY_ROTATE_DAYS)?,
            key_reread_secs,
            key_max_age_secs,
            limits: Limits {
                per_address,
                shared,
                sign_ups_per_address,
                authorize_per_session: whole(
                    get,
                    AUTHORIZE_PER_SESSION_ENV,
                    AUTHORIZE_PER_SESSION,
                )?,
            },
            proxy,
        })
    }

    /// Where a browser opens the service: the origin and the base path.
    /// Invite links and the page's own links start here.
    pub fn public_url(&self) -> String {
        format!("{}{}", self.origin.trim_end_matches('/'), self.base_path)
    }

    /// Whether the service is served over https, which decides the
    /// cookie's `Secure` flag and `__Host-` prefix.
    pub fn secure_origin(&self) -> bool {
        self.origin.starts_with("https://")
    }

    pub fn session_idle_secs(&self) -> u64 {
        self.session_idle_hours * 3600
    }

    pub fn session_max_secs(&self) -> u64 {
        self.session_max_hours * 3600
    }

    /// The `aud` this service signs: `ordo-deployment:<handle>`.
    pub fn audience(&self) -> String {
        ordo_identity::deployment_token::audience(&self.deployment)
    }
}

fn pool_size(get: &dyn Fn(&str) -> Option<String>) -> Result<usize, IdentityError> {
    match get(DATABASE_POOL_ENV) {
        None => Ok(DEFAULT_POOL_SIZE),
        Some(v) => match v.trim().parse::<usize>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => Err(IdentityError::setting(
                DATABASE_POOL_ENV,
                format!("is `{v}`, which is not a connection count"),
                format!(
                    "Set {DATABASE_POOL_ENV} to a whole number of 1 or more, or unset it for \
                     {DEFAULT_POOL_SIZE}"
                ),
            )),
        },
    }
}

/// A database setting in either form, `None` when unset. In the file form its
/// password follows the file, for every connection made with it.
fn database_setting(
    get: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
    file_var: &'static str,
    size: usize,
    example: &str,
) -> Result<Option<PoolConfig>, IdentityError> {
    let url = ordo_env::secret_from(var, get, &|p| std::fs::read_to_string(p))
        .map_err(|e| {
            IdentityError::setting_caused(
                file_var,
                e.to_string(),
                format!(
                    "Set only one of {var} and {file_var}, and point {file_var} at a readable \
                     file that holds the URL"
                ),
                e,
            )
        })?
        .filter(|v| !v.trim().is_empty());
    let Some(url) = url else {
        return Ok(None);
    };
    let parsed = parse_database_url(&url, size).map_err(|e| {
        let fix = match &e {
            DatabaseUrlError::NotAConnectionString(_) => format!(
                "Set {var} to a URL such as {example}, or to key=value pairs (host=... \
                 port=... user=... dbname=...)"
            ),
            DatabaseUrlError::NoHost => format!("Add the database host to {var}"),
            DatabaseUrlError::NoDatabase => format!("Add the database name to {var}"),
            DatabaseUrlError::NoUser => format!("Add the database role to {var}"),
            DatabaseUrlError::SslMode(_) => format!(
                "Set sslmode in {var} to disable, prefer, require, verify-ca or verify-full"
            ),
        };
        IdentityError::setting_caused(var, e.to_string(), fix, e)
    })?;
    Ok(Some(follow_password(parsed, var, get)))
}

/// Boot refuses a database that is the deployment's or the console's own
/// (2.2). The service may share their cluster, never their database.
fn refuse_shared_database(
    own: &PoolConfig,
    console: Option<&PoolConfig>,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<(), IdentityError> {
    let fix = format!(
        "Create a database of the identity service's own, for example `CREATE DATABASE \
         ordo_identity` on the same cluster, and point {DATABASE_URL_ENV} at it"
    );
    if let Some(db) = get(DEPLOYMENT_PG_DB_ENV) {
        let host = get(DEPLOYMENT_PG_HOST_ENV).unwrap_or_default();
        let port = get(DEPLOYMENT_PG_PORT_ENV)
            .and_then(|p| p.trim().parse::<u16>().ok())
            .unwrap_or(5432);
        if same_database(&db, &host, port, own) {
            return Err(IdentityError::setting(
                DATABASE_URL_ENV,
                format!(
                    "names database `{}` on {}:{}, which is the deployment's own database \
                     ({DEPLOYMENT_PG_DB_ENV})",
                    own.db, own.host, own.port
                ),
                fix,
            ));
        }
    }
    if let Some(c) = console {
        if same_database(&c.db, &c.host, c.port, own) {
            return Err(IdentityError::setting(
                DATABASE_URL_ENV,
                format!(
                    "names database `{}` on {}:{}, which is the console's own database \
                     ({CONSOLE_DATABASE_URL_ENV})",
                    own.db, own.host, own.port
                ),
                fix,
            ));
        }
    }
    Ok(())
}

/// A passkey made under an RP ID asserts only for a page whose host is that
/// id or under it (6.2). The port is free.
fn refuse_origin_outside_rp_id(origin: &Origin, rp_id: &str) -> Result<(), IdentityError> {
    let host = origin.host();
    if host == rp_id || host.ends_with(&format!(".{rp_id}")) {
        return Ok(());
    }
    Err(IdentityError::setting(
        ORIGIN_ENV,
        format!(
            "has host `{host}`, which is not {RP_ID_ENV} (`{rp_id}`) or a host under it, so \
             no passkey made for `{rp_id}` would sign in there"
        ),
        format!(
            "Set {ORIGIN_ENV} to an address whose host is `{rp_id}` (any port, for example \
             https://{rp_id}:8082) or under it (https://id.{rp_id}). To move to another host \
             instead, set {RP_ID_ENV} to it and send every person a new invite: their old \
             passkeys will not sign in there"
        ),
    ))
}

fn client_origins(get: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Origin>, IdentityError> {
    let Some(text) = get(CLIENT_ORIGINS_ENV) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let origin = Origin::parse(entry).ok_or_else(|| {
            IdentityError::setting(
                CLIENT_ORIGINS_ENV,
                format!("holds `{entry}`, which is not scheme://host[:port]"),
                format!(
                    "Set {CLIENT_ORIGINS_ENV} to the console's origin, for example \
                     https://console.example.com, comma-separated when there are more"
                ),
            )
        })?;
        if origin.scheme() == "http" && !origin.is_loopback() {
            return Err(IdentityError::setting(
                CLIENT_ORIGINS_ENV,
                format!("holds `{entry}`, which is http:// on a host that is not loopback"),
                format!("Use the https:// origin in {CLIENT_ORIGINS_ENV}"),
            ));
        }
        out.push(origin);
    }
    Ok(out)
}

/// 64 hex digits, or 43 base64url characters: the 32 bytes of an Ed25519
/// public key.
fn provisioner_key(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<[u8; 32]>, IdentityError> {
    let Some(text) = get(PROVISIONER_KEY_ENV).map(|t| t.trim().to_string()) else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    let bytes = ordo_identity::sealing::unhex(&text)
        .or_else(|| ordo_identity::webauthn::b64url_decode(&text).ok());
    let key = bytes
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .filter(|b| ed25519_dalek::VerifyingKey::from_bytes(b).is_ok());
    match key {
        Some(k) => Ok(Some(k)),
        None => Err(IdentityError::setting(
            PROVISIONER_KEY_ENV,
            "is not an Ed25519 public key",
            format!(
                "Set {PROVISIONER_KEY_ENV} to the provisioning service's public key, 64 hex \
                 digits or 43 base64url characters, or unset it"
            ),
        )),
    }
}

/// Proxy mode, as the door reads it: both settings or neither.
fn proxy(get: &dyn Fn(&str) -> Option<String>) -> Result<Option<Proxy>, IdentityError> {
    let read = |k| {
        get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let (header, trusted) = match (read(PROXY_HEADER_ENV), read(PROXY_TRUSTED_ENV)) {
        (None, None) => return Ok(None),
        (Some(_), None) => {
            return Err(IdentityError::setting(
                PROXY_TRUSTED_ENV,
                format!("is unset while {PROXY_HEADER_ENV} is set"),
                format!(
                    "List the proxies trusted to set the header, such as \
                     {PROXY_TRUSTED_ENV}=10.0.0.0/8, or unset {PROXY_HEADER_ENV}"
                ),
            ))
        }
        (None, Some(_)) => {
            return Err(IdentityError::setting(
                PROXY_HEADER_ENV,
                format!("is unset while {PROXY_TRUSTED_ENV} is set"),
                format!(
                    "Name the header your proxy sets, such as \
                     {PROXY_HEADER_ENV}=CF-Connecting-IP, or unset {PROXY_TRUSTED_ENV}"
                ),
            ))
        }
        (Some(h), Some(t)) => (h, t),
    };
    if axum::http::HeaderName::from_bytes(header.as_bytes()).is_err() {
        return Err(IdentityError::setting(
            PROXY_HEADER_ENV,
            format!("is `{header}`, which is not a header name"),
            format!("Set {PROXY_HEADER_ENV} to a header name such as CF-Connecting-IP"),
        ));
    }
    let mut blocks = Vec::new();
    for entry in trusted.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        blocks.push(Cidr::parse(entry).map_err(|problem| {
            IdentityError::setting(
                PROXY_TRUSTED_ENV,
                format!("holds {problem}"),
                format!("List addresses or CIDR blocks, such as {PROXY_TRUSTED_ENV}=10.0.0.0/8"),
            )
        })?);
    }
    Ok(Some(Proxy {
        header,
        trusted: blocks,
    }))
}

fn whole(
    get: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
    r: Range,
) -> Result<u64, IdentityError> {
    match get(var) {
        None => Ok(r.default),
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if (r.min..=r.max).contains(&n) => Ok(n),
            _ => Err(IdentityError::setting(
                var,
                format!(
                    "is `{v}`, which is not a whole number of {} from {} to {}",
                    r.unit, r.min, r.max
                ),
                format!(
                    "Set {var} to {} to {} {}, or unset it for {}",
                    r.min, r.max, r.unit, r.default
                ),
            )),
        },
    }
}

/// A deployment handle: lowercase letters, digits and dashes, at most 63.
pub fn valid_handle(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 63
        && h.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !h.starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn with(extra: &[(&str, &str)]) -> Result<IdentityConfig, IdentityError> {
        let mut v: HashMap<String, String> = HashMap::from([
            (
                DATABASE_URL_ENV.to_string(),
                "host=/tmp user=identity dbname=ordo_identity".to_string(),
            ),
            (
                ORIGIN_ENV.to_string(),
                "https://console.example.com:8082".to_string(),
            ),
        ]);
        for (k, val) in extra {
            v.insert(k.to_string(), val.to_string());
        }
        IdentityConfig::from_vars(&|k| v.get(k).cloned())
    }

    fn refused(extra: &[(&str, &str)]) -> &'static str {
        with(extra)
            .expect_err("refused")
            .setting_name()
            .expect("names a setting")
    }

    #[test]
    fn the_defaults_are_the_owners_answers() {
        let c = with(&[]).unwrap();
        assert_eq!(c.session_idle_hours, 168);
        assert_eq!(c.session_max_hours, 720);
        assert_eq!(c.invite_days, 7);
        assert_eq!(c.token_secs, 600);
        assert_eq!(c.peer_token_secs, 300);
        assert_eq!(c.peer_max_chain, 8);
        assert_eq!(c.client_assertion_secs, 120);
        assert_eq!(c.clock_leeway_secs, 30);
        assert_eq!(c.key_rotate_days, 90);
        assert_eq!(c.key_reread_secs, 30);
        assert_eq!(c.key_max_age_secs, KEY_MAX_AGE_SECS.default);
        let age = |vars: &[(&str, &str)]| with(vars).unwrap().key_max_age_secs;
        assert_eq!(age(&[(KEY_REREAD_SECS_ENV, "300")]), 900);
        assert_eq!(age(&[(KEY_REREAD_SECS_ENV, "1")]), 10);
        assert_eq!(age(&[(KEY_MAX_AGE_SECS_ENV, "0")]), 0, "no limit");
        assert_eq!(age(&[(KEY_MAX_AGE_SECS_ENV, "60")]), 60);
        assert_eq!(c.deployment, "main");
        assert_eq!(c.audience(), "ordo-deployment:main");
        assert_eq!(c.listen.to_string(), "127.0.0.1:8082");
        assert_eq!(c.rp_id, "console.example.com");
        assert_eq!(c.origin, "https://console.example.com:8082");
        assert_eq!(
            c.key_file,
            PathBuf::from("/var/lib/ordo-identity/identity.key")
        );
    }

    #[test]
    fn each_out_of_range_value_names_its_setting() {
        for (var, bad) in [
            (SESSION_IDLE_ENV, "0"),
            (SESSION_IDLE_ENV, "721"),
            (SESSION_MAX_ENV, "2161"),
            (INVITE_DAYS_ENV, "31"),
            (TOKEN_SECS_ENV, "59"),
            (TOKEN_SECS_ENV, "3601"),
            (PEER_TOKEN_SECS_ENV, "29"),
            (PEER_TOKEN_SECS_ENV, "3601"),
            (CLIENT_ASSERTION_SECS_ENV, "9"),
            (CLIENT_ASSERTION_SECS_ENV, "601"),
            (CLOCK_LEEWAY_SECS_ENV, "301"),
            (CLOCK_LEEWAY_SECS_ENV, "soon"),
            (KEY_ROTATE_DAYS_ENV, "soon"),
            (KEY_REREAD_SECS_ENV, "0"),
            (KEY_REREAD_SECS_ENV, "301"),
            (KEY_MAX_AGE_SECS_ENV, "59"),
            (KEY_MAX_AGE_SECS_ENV, "3601"),
            (LISTEN_ENV, "nowhere"),
            (DEPLOYMENT_ENV, "Main"),
            (PROVISIONER_KEY_ENV, "abc"),
            (CLIENT_ORIGINS_ENV, "http://console.example.com"),
            (DATABASE_POOL_ENV, "0"),
        ] {
            assert_eq!(refused(&[(var, bad)]), var, "{var}={bad}");
        }
        assert_eq!(
            with(&[(KEY_ROTATE_DAYS_ENV, "0")]).unwrap().key_rotate_days,
            0
        );
        assert_eq!(
            with(&[(SESSION_IDLE_ENV, "12"), (SESSION_MAX_ENV, "24")])
                .unwrap()
                .session_max_hours,
            24
        );
    }

    /// The overlap's name before "consumer" became "grantee" (owner,
    /// 2026-12-12) still counts when the new one is unset; both, with
    /// different values, refuse the boot naming both.
    #[test]
    fn the_overlap_s_earlier_name_is_read_and_two_different_values_refused() {
        let c = with(&[(OLD_GRANTEE_KEY_OVERLAP_SECS_ENV, "60")]).unwrap();
        assert_eq!(c.grantee_key_overlap_secs, 60);
        let c = with(&[(GRANTEE_KEY_OVERLAP_SECS_ENV, "90")]).unwrap();
        assert_eq!(c.grantee_key_overlap_secs, 90);
        let e = with(&[
            (GRANTEE_KEY_OVERLAP_SECS_ENV, "90"),
            (OLD_GRANTEE_KEY_OVERLAP_SECS_ENV, "60"),
        ])
        .expect_err("both");
        assert!(
            e.to_string().contains(GRANTEE_KEY_OVERLAP_SECS_ENV)
                && e.to_string().contains(OLD_GRANTEE_KEY_OVERLAP_SECS_ENV),
            "{e}"
        );
        assert_eq!(
            refused(&[(OLD_GRANTEE_KEY_OVERLAP_SECS_ENV, "soon")]),
            GRANTEE_KEY_OVERLAP_SECS_ENV
        );
    }

    #[test]
    fn a_max_below_idle_is_refused_naming_the_max() {
        assert_eq!(
            refused(&[(SESSION_IDLE_ENV, "48"), (SESSION_MAX_ENV, "24")]),
            SESSION_MAX_ENV
        );
    }

    #[test]
    fn the_origin_must_sit_at_or_under_the_rp_id_and_the_refusal_names_both() {
        assert!(with(&[
            (ORIGIN_ENV, "https://id.console.example.com"),
            (RP_ID_ENV, "console.example.com")
        ])
        .is_ok());
        assert!(with(&[
            (ORIGIN_ENV, "http://localhost:8082"),
            (RP_ID_ENV, "localhost")
        ])
        .is_ok());
        let e = with(&[
            (ORIGIN_ENV, "https://id.example.com"),
            (RP_ID_ENV, "console.example.com"),
        ])
        .unwrap_err();
        assert_eq!(e.setting_name(), Some(ORIGIN_ENV));
        assert!(e.to_string().contains(RP_ID_ENV), "{e}");
        // `evilconsole.example.com` is not under `console.example.com`.
        assert_eq!(
            refused(&[
                (ORIGIN_ENV, "https://evilconsole.example.com"),
                (RP_ID_ENV, "console.example.com")
            ]),
            ORIGIN_ENV
        );
        assert_eq!(
            refused(&[(ORIGIN_ENV, "http://id.example.com")]),
            ORIGIN_ENV
        );
    }

    #[test]
    fn the_database_is_required_and_never_the_deployments_or_the_consoles() {
        let e = IdentityConfig::from_vars(&|k| {
            (k == ORIGIN_ENV).then(|| "https://console.example.com".to_string())
        })
        .unwrap_err();
        assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV));
        assert_eq!(
            refused(&[
                (DEPLOYMENT_PG_DB_ENV, "ordo_identity"),
                (DEPLOYMENT_PG_HOST_ENV, "/tmp"),
                (DEPLOYMENT_PG_PORT_ENV, "5432")
            ]),
            DATABASE_URL_ENV
        );
        let e = with(&[(
            CONSOLE_DATABASE_URL_ENV,
            "host=/tmp user=console dbname=ordo_identity",
        )])
        .unwrap_err();
        assert_eq!(e.setting_name(), Some(DATABASE_URL_ENV));
        assert!(e.to_string().contains(CONSOLE_DATABASE_URL_ENV), "{e}");
        assert!(with(&[(
            CONSOLE_DATABASE_URL_ENV,
            "host=/tmp user=console dbname=ordo_console",
        )])
        .is_ok());
    }
}
