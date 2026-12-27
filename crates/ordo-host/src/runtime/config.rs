//! The deployment's configuration: the types `RuntimeConfig` holds, the
//! environment readers behind them, and `RuntimeConfig::from_env`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ordo_api::PageKey;
use ordo_crypto::SpaceId;
use ordo_exec::PoolConfig;

use super::blob::blob_from_env;
use super::credentials::{
    credentials_from_env, default_tenant_credential_is_answerable, exit_bundles_from_env,
    import_bundles_from_env, legacy_routing, random_replica_id,
};
use super::custody::custody_from_env;

mod boot_refusal;

// The refusal lives in a leaf, so the settings an upgrade tightened name it
// without naming this file.
pub use boot_refusal::BootRefusal;

// ── configuration ────────────────────────────────────────────────────────

/// Which custody the operator selected.
///
/// **An explicit selector, never inferred** from which other variables
/// happen to be set: a deployment that meant `sealed-master` and mistyped
/// the file path must get a refusal, never a silent demotion to something
/// weaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustodyChoice {
    /// `ORDO_MASTER_KEY` — a **plaintext master key in the process
    /// environment**. Kept and first-class for a laptop and a small
    /// self-host, and printed as such so the posture is never invisible.
    Local,
    /// `ORDO_MASTER_KEY_FILE` + `ORDO_MASTER_KEY_PASSPHRASE_FILE`. The file
    /// may travel with the deployment; the passphrase belongs in the
    /// orchestrator's secret store. Neither alone opens anything.
    SealedMaster {
        path: std::path::PathBuf,
        passphrase: std::path::PathBuf,
    },
    /// The repository's constant. Selectable only with
    /// `ORDO_DEV_UNSAFE_TEST_KEYS`.
    Test,
}

impl CustodyChoice {
    pub(super) fn label(&self) -> &'static str {
        match self {
            CustodyChoice::Local => "local (env master key)",
            CustodyChoice::SealedMaster { .. } => "sealed-master (file)",
            CustodyChoice::Test => "test (UNSAFE — repository constant)",
        }
    }

    /// The master key source behind this choice, for the two arms that have
    /// one.
    pub(super) fn source(&self) -> Option<ordo_crypto::master::MasterKeySource> {
        match self {
            CustodyChoice::Local => Some(ordo_crypto::master::MasterKeySource::Env),
            CustodyChoice::SealedMaster { path, passphrase } => {
                Some(ordo_crypto::master::MasterKeySource::SealedFile {
                    path: path.clone(),
                    passphrase: passphrase.clone(),
                })
            }
            CustodyChoice::Test => None,
        }
    }
}

/// Which store a space's bytes are in.
///
/// The bytes tier's switch (`plan-tenant-storage.md` §2 B-C1, §11 U5):
/// explicit, no default that changes behaviour, and an unknown value
/// refuses at boot rather than serving every tenant out of the
/// deployment's own bucket while looking healthy doing it.
///
/// The database tier once had a twin, `ORDO_PG_ROUTING`, and it is gone
/// (ruled 2026-10-06): every tenant has a database of its own, so there is
/// nothing left to choose there. A bucket of a tenant's own stays optional,
/// which is why this switch remains.
///
/// B-C1 also gives the argument for why the mode cannot be inferred from
/// the table having rows, and it is sharper here than on the database
/// side: `$spacebucket` rows can already be written by a deployment that
/// later turns routing on, because the op that writes them is gated on
/// registration rather than on a resolver. Inferring would start a
/// deployment reading attachments nobody configured it to honour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlobRouting {
    /// Every space's bytes are in the store `ORDO_BLOB_STORE` named. The
    /// default, and what every deployment before U5 was.
    #[default]
    Single,
    /// A space with a `$spacebucket` row resolves to its own bucket; every
    /// other space resolves to the deployment's store. Requires a
    /// credential provider, and refuses at boot without one.
    Attached,
}

/// Every §1.1 value, already validated. Holds no environment access of its
/// own: [`RuntimeConfig::from_env`] is the only reader in the binary.
pub struct RuntimeConfig {
    pub pg: PoolConfig,
    /// Whether a space's bytes are reached through one store or through
    /// its own attachment (18e U5). See [`BlobRouting`].
    pub blob_routing: BlobRouting,
    pub addr: SocketAddr,
    pub shutdown_grace: Duration,
    pub space: SpaceId,
    pub custody: CustodyChoice,
    /// Settings this release refuses that the deployment still sets
    /// (owner ruling 2026-11-02). Settled at boot by
    /// [`crate::tightened::settle_on`]: a new deployment is refused, a
    /// running one serves with a warning. Empty in every in-process harness.
    pub tightened: Vec<crate::tightened::Tightened>,
    /// The 32 bytes behind the token key. Held rather than the `TokenKey`
    /// itself because a program swap rebuilds the door and `TokenKey` is
    /// deliberately not `Clone`.
    pub token_secret: [u8; 32],
    pub page_key: PageKey,
    /// `None` disables the checkpoint and attestation features and says so.
    pub checkpoint: Option<ordo_commandlog::sign::Ed25519Signer>,
    /// Whether `ORDO_SECURITY_CHECKPOINT_KEY` is set and parses. The boot
    /// replaces it with whether a key was found at all, the set one or the
    /// one made at first boot (`security_key`); this is for the census.
    pub security_checkpoint: bool,
    /// Read, recorded, and not acted on — see [`RuntimeConfig::from_env`].
    pub apex_domain: Option<String>,
    /// The CORS allowlist (`ORDO_CORS_ORIGINS`, 14g). `None` is same-origin
    /// only, which is the door's behaviour before the setting existed.
    pub cors: Option<ordo_api::cors::CorsPolicy>,
    /// Where a space's blob bytes go, and how the log should name it.
    /// `None` is a deployment that has configured no store; whether that is
    /// legitimate is a question about the *program* — see [`blob_needed`].
    pub blob: Option<BlobBinding>,
    /// Where `std.space.export` writes bundles: `ORDO_EXIT_BUNDLE_DIR`.
    /// `None` leaves both exit ops unregistered and the census says so.
    pub exit_bundles: Option<std::path::PathBuf>,
    /// Where `std.space.import` READS staged bundles:
    /// `ORDO_IMPORT_BUNDLE_DIR`. `None` leaves the import op unregistered.
    ///
    /// A second directory rather than a second use of the one above, argued
    /// at [`crate::exit_ops::ExitOps::imports`]: exports land under a
    /// per-space tree, so an import that named a path inside it would be a
    /// caller naming another space's directory.
    pub import_bundles: Option<std::path::PathBuf>,
    /// This process's identity in `$usage_replica` (`ORDO_REPLICA_ID`,
    /// default eight random hex characters). A replica that restarts is a
    /// new replica — its rows still sum, and the old one's stay `'open'`
    /// as the record of what it lost.
    pub replica: String,
    /// `usage.flush`'s own cadence: `ORDO_USAGE_FLUSH_SECS`, default 60.
    /// A shorter flush costs one write per replica per interval and loses
    /// less on a crash; `howto-operating.md` states the trade.
    pub usage_flush: Duration,
    /// `usage.rollup`'s own cadence: `ORDO_USAGE_ROLLUP_SECS`, default
    /// 3600 (one hour — the billing grain, and it keeps `$usage` at 24
    /// rows per space per day). A shorter rollup makes quotas and
    /// dashboards fresher at the cost of more `$usage` rows;
    /// `howto-operating.md` states the trade.
    pub usage_rollup: Duration,
    /// How a sync feed paces its reads: `ORDO_SYNC_PAGE_ROWS` (default 50,
    /// 1 to 1,000) and `ORDO_SYNC_PAGE_WAIT_MS` (default 50, 0 to 10,000).
    /// Read once, here, and nowhere else; `ApiState.sync` carries them.
    pub sync: ordo_api::SyncPacing,
    /// The authentication surface: `None` when `ORDO_AUTH_METHODS` is
    /// unset, which is a deployment that verifies tokens somebody else
    /// minted and says so in the census.
    pub auth: Option<AuthConfig>,
    /// The tenant credential provider: `None` when `ORDO_TENANT_CREDENTIALS`
    /// is unset, which is legitimate: the label `$deployment` is answered
    /// with the deployment's own password either way, and only a cluster
    /// dialled under a label of its own needs one. See
    /// [`credentials_from_env`] and [`tenant_credentials`].
    pub credentials: Option<Arc<ordo_exec::creds::Dir>>,
    /// Which platform ops require a fresh passkey assertion: the app
    /// developer's setting, `ORDO_STEP_UP_EXEMPT_OPS`, and the strict
    /// `ORDO_PRESENCE_ON_READS`. The default is every op that changes
    /// something. See [`crate::presence`].
    pub presence: crate::presence::PresencePolicy,
    /// Which tenant roles may pause and resume their own tenant (27ar): the
    /// app developer's setting, `ORDO_TENANT_PAUSE_ROLES` and
    /// `ORDO_TENANT_RESUME_ROLES`. The default is none, which leaves pausing
    /// to the deployment owner. See [`crate::pause::PausePolicy`].
    pub pausing: crate::pause::PausePolicy,
    /// Which tenant roles may move their own tenant off a revoked version
    /// (ruled 2026-11-05): `ORDO_VERSIONS_TENANT_MOVE_ROLES`, none by
    /// default. See [`crate::revoked_moves::MovePolicy`].
    pub version_moves: crate::revoked_moves::MovePolicy,
    /// Which delete ops a delegated token may call: the app developer's
    /// setting, `ORDO_DELEGABLE_OPS`. The default is none, and platform
    /// writes cannot be opened at all. See [`crate::delegable`].
    pub delegable: crate::delegable::DelegablePolicy,
    /// The app developer's default per op: which roles may call it in a
    /// tenant that has not changed it (`ORDO_ACCESS_TEMPLATE`). The default
    /// names no op. See [`crate::access_template`].
    pub access_template: crate::access_template::AccessTemplate,
    /// The principals made owners of the deployment's own space at boot:
    /// `ORDO_DEPLOYMENT_OWNERS`. Empty is the default. See
    /// [`crate::provision::ensure_deployment_owners`].
    pub deployment_owners: Vec<String>,
    /// What the environment says about self-serve provisioning and its two
    /// limits. It seeds the stored setting on a boot that finds none. See
    /// [`crate::self_serve`].
    pub provisioning: crate::self_serve::SelfServeConfig,
    /// What credential recovery does and how long it takes: the deployment
    /// owner's settings, all `ORDO_RECOVERY_*`, each with a default and each
    /// refused rather than clamped. See [`crate::recovery::RecoveryPolicy`].
    pub recovery: crate::recovery::RecoveryPolicy,
    /// The second step: `ORDO_AUTH_SECOND_FACTOR` and its companions, each
    /// with a default and each refused rather than clamped. See
    /// [`crate::second_factors::SecondFactorConfig`].
    pub second_factor: crate::second_factors::SecondFactorConfig,
    /// The mail channel: `ORDO_MAIL_KIND` and its companions. `None`, the
    /// default, sends no mail. See [`crate::mail::MailChannel::from_vars`].
    pub mail: Option<crate::mail::MailChannel>,
}

/// What `ORDO_AUTH_METHODS` and its companions decided.
///
/// One variable names the methods, in the style `ORDO_KEY_PROVIDER` and
/// `ORDO_BLOB_STORE` already use: a word the operator writes, and a refusal
/// that names the words that exist when they write another one.
pub struct AuthConfig {
    /// Configured method names. **Only `password` is wireable today**, see
    /// [`RuntimeConfig::from_env`] for why a name this binary cannot serve
    /// is a refused boot rather than a quietly missing login button.
    pub methods: Vec<String>,
    /// `ORDO_SESSION_SECS`, default 3600. How long one token is good for.
    pub session_secs: u64,
    /// `ORDO_SESSION_MAX_SECS`, default 43200 (twelve hours). How long a
    /// session may be continued by `/auth/refresh` before a ceremony is
    /// required again.
    pub session_max_secs: u64,
    /// `ORDO_REMEMBER` and `ORDO_REMEMBER_SECS`: staying signed in across a
    /// reload, on by default for 30 idle days ([`crate::renewal`]).
    pub remember: crate::renewal::RememberConfig,
    /// The deployment's layer of the session policy: the four values above
    /// as defaults, and the `*_LIMIT` settings ([`crate::session_policy`]).
    pub session_layers: crate::session_policy::Deployment,
    /// Whether an authenticator nobody invited becomes an account.
    /// `ORDO_AUTH_PROVISIONING` = `invite-only` (default) | `auto-onboard`.
    pub auto_onboard: bool,
    /// The relying party, present exactly when `passkey` is among the
    /// methods. Built by [`relying_party_from_env`], which refuses a boot
    /// that names `passkey` without one.
    pub relying_party: Option<ordo_identity::RelyingParty>,
    /// The OAuth2 connections among the methods, each checked, with its
    /// client secret read from its file (`plan-auth-federated.md` §5.3).
    pub oauth2: Vec<ordo_identity::oauth2::OAuth2Connection>,
    /// The OIDC connections among the methods (`plan-auth-federated.md`
    /// §4): Google, Microsoft, and any issuer with discovery.
    pub oidc: Vec<ordo_identity::oidc::OidcConnection>,
    /// The deny list an outside provider's endpoints are checked against:
    /// the categories, plus `ORDO_EGRESS_DENY_CIDRS`.
    pub egress_deny: ordo_egress::DenyList,
    /// The anchors an outside provider's certificate is checked against: the
    /// public root program, plus the PEM file `ORDO_AUTH_PROVIDER_CA_FILE`
    /// names, for a provider behind a private CA. Unset, the public program
    /// alone.
    pub egress_roots: ordo_egress::TlsRoots,
    /// `ORDO_AUTH_HUMAN_CHECK`: the Turnstile check at `begin`. `None` is off,
    /// the default (`plan-auth-federated.md` §7.4 E15).
    pub human_check: Option<crate::auth::human::HumanCheck>,
    /// The emailed-code numbers, present exactly when `email` is a method
    /// (`plan-auth-federated.md` §7.4). It needs `ORDO_MAIL_KIND`.
    pub email: Option<crate::email_code::EmailCodePolicy>,
    /// The emailed-code numbers for confirming a person's own address
    /// ([`crate::contact_email`]): present whenever the deployment sends
    /// mail, whether or not `email` is a sign-in method.
    pub contact_codes: Option<crate::email_code::EmailCodePolicy>,
    /// `ORDO_EMAIL_REQUIRED`: which ops need a verified address. Off by
    /// default.
    pub email_required: crate::contact_email::Requirement,
    /// `ORDO_EMAIL_CHANGE_TOUCH`: a passkey touch to change or remove an
    /// email. On by default.
    pub email_change_touch: bool,
    /// `ORDO_AUTH_RETURN_URLS`, read by origin: where an outside provider
    /// and a subdomain hand-off may send the browser back to. `None` when
    /// unset, which leaves the hand-off refusing every return.
    pub returns: Option<ordo_identity::origin::OriginList>,
    /// `ORDO_AUTH_HANDOFF_SECS`, default 60: how long a hand-off code lives.
    pub handoff_secs: u64,
    /// `ORDO_AUTH_LINKING` (on by default) and `ORDO_AUTH_LINKING_SECS`
    /// (300): linking by claim (`plan-auth-federated.md` step 7).
    pub linking: crate::auth::claim::Linking,
    /// `ORDO_AUTH_GUEST` (off by default) and `ORDO_AUTH_GUEST_TTL_SECS`:
    /// guest sign-in (`plan-auth-federated.md` §7A). The first seeds the
    /// stored setting.
    pub guest: crate::auth::guest::GuestConfig,
    /// `ORDO_AUTH_CONSOLE_SESSION_SECS` (900): how long a console key
    /// session lasts (`plan-console.md` 8.2, G14).
    pub console_session_secs: u64,
    /// `ORDO_AUTH_PASSWORD_PENDING_MAX` (10000): how many password
    /// challenges may wait unanswered at once. A `begin` past it is refused
    /// naming the setting.
    pub password_pending_max: u64,
    /// `ORDO_AUTH_TENANT_PROVIDERS=on`: tenants may add their own sign-in
    /// providers (`plan-tenant-providers.md`). Holds `ORDO_PUBLIC_URL` when
    /// on; `None`, the default, is off.
    pub tenant_providers: Option<String>,
    /// `ORDO_AUTH_OIDC_*`: the deployment's OIDC layer, read once for every
    /// OIDC connection, the deployment's and each tenant's own.
    pub oidc_defaults: crate::oidc::OidcDefaults,
    /// `ORDO_AUTH_METHODS_MAX_AGE`: how long `GET /auth/methods` may be kept.
    pub methods_max_age: u64,
    /// `ORDO_AUTH_TENANT_LOCK_WAIT_MS`: how long a guarded change to a
    /// tenant's owners waits for the tenant's lock.
    pub tenant_lock_wait_ms: u64,
}

/// `ORDO_WILDCARD_ORIGINS`: `on` lets `https://*.example.com` stand in the
/// three origin lists. Off by default (owner ruling 2026-10-09).
pub fn wildcards_from_env() -> Result<bool, BootRefusal> {
    ordo_identity::origin::wildcards_setting(
        std::env::var(ordo_identity::origin::WILDCARD_SETTING)
            .ok()
            .as_deref(),
    )
    .map_err(|detail| BootRefusal::Invalid {
        var: ordo_identity::origin::WILDCARD_SETTING,
        detail,
    })
}

/// The on/off settings the boot checks with `ordo_env::switch` before
/// anything reads them leniently. Each is off by default.
pub const SWITCH_SETTINGS: [&str; 5] = [
    crate::quotas::LEDGER_ENV,
    crate::metrics::PER_SPACE_ENV,
    "ORDO_WORKER_PRUNE",
    "ORDO_DEV_UNSAFE_BLOB_STORE",
    "ORDO_DEV_UNSAFE_BUCKET_ENDPOINT",
];

/// `ORDO_AUTH_TEMPORARY_PASSWORDS`, read with the one on/off reader; off
/// by default. `allow`, its first spelling, still means on, so a deployment
/// that set it keeps it.
pub(super) fn temporary_passwords_from(raw: Option<&str>) -> Result<bool, BootRefusal> {
    if raw.is_some_and(|v| v.trim().eq_ignore_ascii_case("allow")) {
        return Ok(true);
    }
    ordo_env::switch_from(raw, false).map_err(|detail| BootRefusal::Invalid {
        var: "ORDO_AUTH_TEMPORARY_PASSWORDS",
        detail,
    })
}

/// `ORDO_AUTH_HANDOFF_SECS`: 1 to 300, unset for the default.
fn handoff_secs_from(raw: Option<&str>) -> Result<u64, BootRefusal> {
    let default = crate::auth::handoff::DEFAULT_SECS;
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(default);
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if (1..=crate::auth::handoff::MAX_SECS).contains(&n) => Ok(n),
        _ => Err(BootRefusal::Invalid {
            var: "ORDO_AUTH_HANDOFF_SECS",
            detail: format!(
                "`{raw}` is not 1 to {} seconds; unset it for the default, {default}",
                crate::auth::handoff::MAX_SECS
            ),
        }),
    }
}

/// One bounded number setting: unset is `default`; anything outside
/// `min..=max` refuses the boot, naming the setting, the bounds and the
/// default.
pub(super) fn bounded_setting(
    env: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, BootRefusal> {
    let Some(raw) = env(var).filter(|r| !r.trim().is_empty()) else {
        return Ok(default);
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(BootRefusal::Invalid {
            var,
            detail: format!(
                "`{}` is not a number from {min} to {max}; unset it for the default, {default}",
                raw.trim()
            ),
        }),
    }
}

/// How many connections the door's store pool may hold
/// ([`store_pool_config`]).
pub const STORE_POOL_SIZE_ENV: &str = "ORDO_PG_STORE_POOL_SIZE";

/// The default for [`STORE_POOL_SIZE_ENV`]: 4.
///
/// About a dozen sign-in stores share this pool, each serialised through its
/// own job loop, so the most it can ever use at once is one per store. One
/// connection meant one slow commit turned every other store away (board
/// task `store-pool-held-blocks-signin`: one `INSERT` waited 2017 ms on its
/// WAL fsync and the ceremony store was refused `server_busy`). Four lets
/// three other stores carry on while one commit stalls. Connections dial on
/// demand and close after `ORDO_PG_IDLE_SECS`, so an idle deployment still
/// holds one, and a busy one at most 3 more than it did.
pub const STORE_POOL_SIZE_DEFAULT: u64 = 4;

/// The most [`STORE_POOL_SIZE_ENV`] accepts: more than one per store buys
/// nothing, since each store runs one statement at a time.
pub const STORE_POOL_SIZE_MAX: u64 = 32;

/// How long a store waits for a free connection in that pool, in
/// milliseconds ([`store_pool_config`]).
pub const STORE_ACQUIRE_TIMEOUT_ENV: &str = "ORDO_PG_STORE_ACQUIRE_TIMEOUT_MS";

/// The default for [`STORE_ACQUIRE_TIMEOUT_ENV`]: 10 seconds.
///
/// A store waits behind statements, not behind requests. A disk stall
/// slows every commit at once, so with all connections stuck the wait has
/// to outlast the stall. The stall seen was 2 s on a CI runner; cloud
/// volumes stall for a few seconds too. 10 s rides out one 5 times that
/// long, and stays well inside the 30 s `ORDO_PG_STATEMENT_TIMEOUT_MS`
/// and the time a person waits on a sign-in page. The request pool keeps
/// its own 2 s (`ORDO_PG_ACQUIRE_TIMEOUT_MS`): there a long wait is a
/// queue of requests, which should be refused early.
pub const STORE_ACQUIRE_TIMEOUT_DEFAULT_MS: u64 = 10_000;

/// The longest [`STORE_ACQUIRE_TIMEOUT_ENV`] accepts: a minute.
pub const STORE_ACQUIRE_TIMEOUT_MAX_MS: u64 = 60_000;

/// The door's store pool: `pg` resized by [`STORE_POOL_SIZE_ENV`] and
/// [`STORE_ACQUIRE_TIMEOUT_ENV`]. A value that is not a number in range
/// refuses naming the setting, the range and the default. Public so a test
/// builds the pool exactly as a server does.
pub fn store_pool_config(
    env: &dyn Fn(&str) -> Option<String>,
    pg: &PoolConfig,
) -> Result<PoolConfig, BootRefusal> {
    let size = bounded_setting(
        env,
        STORE_POOL_SIZE_ENV,
        STORE_POOL_SIZE_DEFAULT,
        1,
        STORE_POOL_SIZE_MAX,
    )?;
    let wait = bounded_setting(
        env,
        STORE_ACQUIRE_TIMEOUT_ENV,
        STORE_ACQUIRE_TIMEOUT_DEFAULT_MS,
        1,
        STORE_ACQUIRE_TIMEOUT_MAX_MS,
    )?;
    Ok(PoolConfig {
        size: size as usize,
        acquire_timeout: Duration::from_millis(wait),
        ..pg.clone()
    })
}

/// The sync feed's pacing: `ORDO_SYNC_PAGE_ROWS` and
/// `ORDO_SYNC_PAGE_WAIT_MS`. Unset is the default; a value outside its
/// bounds, or not a number, refuses the boot naming the setting.
fn sync_pacing_from(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ordo_api::SyncPacing, BootRefusal> {
    let (rows_min, rows_max) = ordo_api::SYNC_PAGE_ROWS_BOUNDS;
    let (wait_min, wait_max) = ordo_api::SYNC_PAGE_WAIT_MS_BOUNDS;
    let page_rows = bounded_setting(
        env,
        "ORDO_SYNC_PAGE_ROWS",
        ordo_api::DEFAULT_SYNC_PAGE_ROWS as u64,
        rows_min as u64,
        rows_max as u64,
    )?;
    let page_wait_ms = bounded_setting(
        env,
        "ORDO_SYNC_PAGE_WAIT_MS",
        ordo_api::DEFAULT_SYNC_PAGE_WAIT_MS,
        wait_min,
        wait_max,
    )?;
    Ok(ordo_api::SyncPacing {
        page_rows: page_rows as usize,
        page_wait: Duration::from_millis(page_wait_ms),
    })
}

/// The fixed limits that are settings: how long an outside provider's
/// hand-off lives, how long one provider request may take, the mail
/// subject and text caps, the door's identity key fetch and the step
/// door's reads and clones. Read at every boot and installed before any
/// request is served. (Turnstile's timeout and the recovery settings are read
/// where those are built.)
fn install_limits(env: &dyn Fn(&str) -> Option<String>) -> Result<(), BootRefusal> {
    let handoff = bounded_setting(
        env,
        "ORDO_AUTH_PROVIDER_HANDOFF_SECS",
        ordo_identity::HANDOFF_TTL_SECS,
        10,
        600,
    )?;
    let request = bounded_setting(
        env,
        "ORDO_AUTH_PROVIDER_REQUEST_SECS",
        crate::federation::FETCH_TIMEOUT.as_secs(),
        1,
        60,
    )?;
    let subject = bounded_setting(
        env,
        "ORDO_MAIL_SUBJECT_MAX_BYTES",
        ordo_egress::smtp::SUBJECT_CAP as u64,
        20,
        998,
    )?;
    let text = bounded_setting(
        env,
        "ORDO_MAIL_TEXT_MAX_BYTES",
        ordo_egress::smtp::TEXT_CAP as u64,
        1024,
        1024 * 1024,
    )?;
    // The door's identity key fetch (ORDO_IDENTITY_*) and the step door
    // (ORDO_PROMOTION_*): owner, 2026-12-24, a fixed number is a setting.
    let key_refresh = bounded_setting(
        env,
        "ORDO_IDENTITY_REFRESH_SECS",
        crate::identity_keys::REFRESH_SECS,
        60,
        86_400,
    )?;
    let key_gap = bounded_setting(
        env,
        "ORDO_IDENTITY_UNKNOWN_KEY_GAP_SECS",
        crate::identity_keys::UNKNOWN_KID_GAP_SECS,
        10,
        3600,
    )?;
    let key_fetch = bounded_setting(
        env,
        "ORDO_IDENTITY_FETCH_TIMEOUT_SECS",
        crate::identity_keys::FETCH_TIMEOUT.as_secs(),
        1,
        60,
    )?;
    let key_bytes = bounded_setting(
        env,
        "ORDO_IDENTITY_KEY_SET_MAX_BYTES",
        crate::identity_keys::MAX_SET_BYTES as u64,
        1024,
        4 * 1024 * 1024,
    )?;
    let step_bytes = bounded_setting(
        env,
        "ORDO_PROMOTION_MAX_ANSWER_BYTES",
        crate::step_door::MAX_ANSWER_BYTES as u64,
        64 * 1024,
        256 * 1024 * 1024,
    )?;
    let step_read = bounded_setting(
        env,
        "ORDO_PROMOTION_READ_TIMEOUT_SECS",
        crate::step_door::READ_SECS,
        1,
        3600,
    )?;
    let step_clone = bounded_setting(
        env,
        "ORDO_PROMOTION_CLONE_TIMEOUT_SECS",
        crate::step_door::CLONE_SECS,
        30,
        3600,
    )?;
    ordo_identity::set_handoff_ttl_secs(handoff);
    crate::identity_keys::set_limits(key_refresh, key_gap, key_fetch, key_bytes);
    crate::step_door::set_limits(step_bytes, step_read, step_clone);
    crate::federation::set_fetch_timeout_secs(request);
    ordo_egress::smtp::set_caps(subject as usize, text as usize);
    Ok(())
}

/// A configured blob store, and the label the startup log prints.
///
/// **This is the last place a bare store is named, and it is a boot-time
/// value rather than a held one.** `ORDO_BLOB_STORE` describes one store,
/// so parsing it produces one store; what the serving paths hold is the
/// resolver built from it, and nothing downstream of [`serve`] takes a
/// `BlobStore` any more. When `AttachedStores` arrives
/// (`plan-tenant-storage.md` §11 U5) this binding becomes the deployment's
/// **default**, the store a space with no attachment row resolves to,
/// which is the same value doing the same job, one seam further down.
pub struct BlobBinding {
    pub store: Arc<dyn ordo_blob::BlobStore>,
    pub label: String,
    /// The deployment's **own** bucket, as the identity
    /// `std.space.attachBucket` refuses (18p §10 B-X3.1). `None` for a
    /// store that is not S3: an `fs:` test double has no endpoint and no
    /// bucket an attachment could name, and §2 B-C4 records that an
    /// attachment can never be an `fs:` target.
    ///
    /// Captured here, from the `S3Config` this function already built,
    /// rather than parsed back out of `label`: a label is for a human to
    /// read and a refusal that depended on its format would break the
    /// first time somebody improved the wording.
    pub own: Option<crate::bucket_ops::OwnStore>,
}

/// Read `ORDO_AUTH_METHODS` and its companions into an [`AuthConfig`].
///
/// # Why an unserviceable method refuses the boot
///
/// Of six `AuthMethodKind` variants, three have an implementation and only
/// **one** can be wired here. Passkey needs the browser ceremony and the
/// relying-party id (`ORDO_APEX_DOMAIN`), which is 5h's remaining deferral;
/// OIDC has `StubOidcProvider`, which models the authorization-code shape
/// and performs no network I/O, so wiring it would be a login button that
/// admits whoever posts the right JSON. SAML, OAuth2 and EmailOtp are enum
/// variants with no implementation at all.
///
/// An operator who writes `ORDO_AUTH_METHODS=google` has said what they
/// want. Starting anyway with that method silently absent would be a
/// deployment that looks configured and refuses every Google login, which
/// is discovered by a user rather than by the person who set the variable.
/// So it is a refusal, and the refusal names what exists.
///
/// # The directory gate is gone
///
/// The credential store, the session stores, and now the directory —
/// which authenticator belongs to which principal — are all durable.
/// `ordo_identity::directory::Directory` is built here over
/// `ordo_host::principal_directory::PgDirectoryStore` unconditionally,
/// the same way it is already built over `PgCredentialStore` below, so
/// `ORDO_AUTH_UNSAFE_MEMORY_DIRECTORY` no longer names anything unsafe to
/// gate. See `docs/roadmap-checklist.md` 20b for what closed and what the
/// durability tests in `ordo-host/tests/auth_durability.rs` prove.
fn auth_from_env(methods: &str) -> Result<AuthConfig, BootRefusal> {
    let methods: Vec<String> = methods
        .split(',')
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    let env = |k: &str| std::env::var(k).ok();
    let wildcards = wildcards_from_env()?;
    let returns = return_urls_from_env(wildcards)?;
    let handoff_secs = handoff_secs_from(env("ORDO_AUTH_HANDOFF_SECS").as_deref())?;
    let linking = crate::auth::claim::from_vars(&env)
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let guest = crate::auth::guest::GuestConfig::from_vars(&env)
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let console_session_secs =
        crate::console_keys::session_secs_from(&env).map_err(|detail| BootRefusal::Invalid {
            var: crate::console_keys::SESSION_SECS_ENV,
            detail,
        })?;
    let (oauth2, oidc) = outside_connections(&methods, &returns)?;
    let (egress_deny, egress_roots, human_check) = egress_from_env()?;
    let Contact {
        email,
        contact_codes,
        email_required,
        email_change_touch,
    } = contact_from_env(&methods)?;
    let relying_party = if methods.iter().any(|m| m == "passkey") {
        Some(relying_party_from_env(wildcards)?)
    } else {
        None
    };
    let Sessions {
        session_secs,
        session_max_secs,
        remember,
        session_layers,
    } = sessions_from_env()?;
    let auto_onboard = auto_onboard_from_env()?;
    let tenant_providers = tenant_providers_from_env(&returns)?;
    let oidc_defaults = crate::oidc::defaults_from_vars(&env)
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let tenant_lock_wait_ms = bounded_setting(
        &env,
        crate::tenant_providers::LOCK_WAIT_ENV,
        crate::tenant_providers::DEFAULT_LOCK_WAIT_MS,
        crate::tenant_providers::MIN_LOCK_WAIT_MS,
        crate::tenant_providers::MAX_LOCK_WAIT_MS,
    )?;
    let methods_max_age = bounded_setting(
        &env,
        crate::auth::methods::MAX_AGE_ENV,
        crate::auth::methods::DEFAULT_MAX_AGE,
        0,
        crate::auth::methods::MAX_MAX_AGE,
    )?;
    let password_pending_max = bounded_setting(
        &env,
        ordo_identity::provider::PASSWORD_PENDING_MAX_ENV,
        ordo_identity::provider::PASSWORD_PENDING_MAX as u64,
        10,
        1_000_000,
    )?;
    Ok(AuthConfig {
        password_pending_max,
        tenant_providers,
        oidc_defaults,
        methods_max_age,
        tenant_lock_wait_ms,
        returns,
        handoff_secs,
        linking,
        guest,
        console_session_secs,
        methods,
        session_secs,
        session_max_secs,
        remember,
        session_layers,
        auto_onboard,
        relying_party,
        oauth2,
        oidc,
        egress_deny,
        egress_roots,
        human_check,
        email,
        contact_codes,
        email_required,
        email_change_touch,
    })
}

/// Where a sign-in may send the browser back to (`ORDO_AUTH_RETURN_URLS`).
fn return_urls_from_env(
    wildcards: bool,
) -> Result<Option<ordo_identity::origin::OriginList>, BootRefusal> {
    let env = |k: &str| std::env::var(k).ok();
    // Where a sign-in may send the browser back to: an outside provider's
    // return leg and a subdomain hand-off (`plan-subdomain-signin.md`).
    // Optional here; required below by an outside provider.
    Ok(match env("ORDO_AUTH_RETURN_URLS") {
        Some(text) if !text.trim().is_empty() => Some(
            crate::federation::parse_return_urls(&text, wildcards).map_err(|detail| {
                BootRefusal::Invalid {
                    var: "ORDO_AUTH_RETURN_URLS",
                    detail,
                }
            })?,
        ),
        _ => None,
    })
}

/// The deployment's outside sign-in connections, OAuth2 and OIDC, one per
/// method that is not built in.
#[allow(clippy::type_complexity)]
fn outside_connections(
    methods: &[String],
    returns: &Option<ordo_identity::origin::OriginList>,
) -> Result<
    (
        Vec<ordo_identity::oauth2::OAuth2Connection>,
        Vec<ordo_identity::oidc::OidcConnection>,
    ),
    BootRefusal,
> {
    let env = |k: &str| std::env::var(k).ok();
    let mut oauth2 = Vec::new();
    let mut oidc = Vec::new();
    for m in methods {
        if m == "password" || m == "passkey" || m == crate::email_code::METHOD {
            continue;
        }
        if !crate::federation::names_a_connection(m, &env) {
            return Err(BootRefusal::Invalid {
                var: "ORDO_AUTH_METHODS",
                detail: format!(
                    "`{m}` is not a method this binary can serve. `password` and `passkey` \
                     and `email` are built in, and an OAuth2 connection is a name with its own \
                     settings ({p}PRESET=discord or github, or {p}KIND=oauth2), and an OIDC \
                     connection likewise ({p}PRESET=google or microsoft, or {p}KIND=oidc). \
                     SAML is not built yet",
                    p = crate::federation::prefix(m),
                ),
            });
        }
        let public_url = required(
            "ORDO_PUBLIC_URL",
            "an outside provider returns the browser to <ORDO_PUBLIC_URL>/auth/callback/<name>",
        )?;
        if !public_url.starts_with("https://") {
            return Err(BootRefusal::Invalid {
                var: "ORDO_PUBLIC_URL",
                detail: "the address providers return the browser to must be https://".into(),
            });
        }
        let Some(return_urls) = returns.clone() else {
            return Err(BootRefusal::Missing {
                var: "ORDO_AUTH_RETURN_URLS",
                why: "an outside provider's sign-in ends by sending the browser back to the \
                      app, and only to an address listed here"
                    .into(),
            });
        };
        let read_file = |path: &str| std::fs::read_to_string(path).map_err(|e| e.to_string());
        if crate::oidc::is_oidc(m, &env) {
            oidc.push(
                crate::oidc::connection_from_vars(m, &env, &read_file, &public_url, &return_urls)
                    .map_err(|detail| BootRefusal::Invalid {
                    var: "ORDO_AUTH_METHODS",
                    detail,
                })?,
            );
            continue;
        }
        let conn =
            crate::federation::connection_from_vars(m, &env, &read_file, &public_url, &return_urls)
                .map_err(|detail| BootRefusal::Invalid {
                    var: "ORDO_AUTH_METHODS",
                    detail,
                })?;
        oauth2.push(conn);
    }
    Ok((oauth2, oidc))
}

/// The egress deny list, the providers' trust anchors and the human check.
fn egress_from_env() -> Result<
    (
        ordo_egress::DenyList,
        ordo_egress::TlsRoots,
        Option<crate::auth::human::HumanCheck>,
    ),
    BootRefusal,
> {
    let env = |k: &str| std::env::var(k).ok();
    // The deployment's deny list and `ORDO_EGRESS_PRIVATE_HOSTS` are parsed
    // here once, at every boot, mail on or off. Sign-in (OIDC, OAuth2) and
    // Turnstile take clones of this list; mail parses the same two settings
    // through the same function.
    let egress_deny = ordo_egress::DenyList::from_vars(&env)
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let egress_roots = provider_roots(&env, &|path: &str| std::fs::read(path))?;
    let human_check = crate::auth::human::from_vars(
        &env,
        &|path: &str| std::fs::read_to_string(path).map_err(|e| e.to_string()),
        egress_deny.clone(),
    )
    .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    Ok((egress_deny, egress_roots, human_check))
}

/// What [`contact_from_env`] reads: the emailed code and a person's own
/// address.
struct Contact {
    email: Option<crate::email_code::EmailCodePolicy>,
    contact_codes: Option<crate::email_code::EmailCodePolicy>,
    email_required: crate::contact_email::Requirement,
    email_change_touch: bool,
}

/// The `email` method, and how a person's own address is confirmed.
fn contact_from_env(methods: &[String]) -> Result<Contact, BootRefusal> {
    let env = |k: &str| std::env::var(k).ok();
    // An emailed code is sent through Ordo's mail setting (owner,
    // 2026-10-08), so `email` without one would be a sign-in that mails
    // nobody. Refused by name.
    let email = if methods.iter().any(|m| m == crate::email_code::METHOD) {
        required(
            crate::mail::KIND_ENV,
            "the `email` method sends its codes through the deployment's mail setting \
             (smtp, resend or sendgrid)",
        )?;
        Some(
            crate::email_code::EmailCodePolicy::from_vars(&env)
                .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?,
        )
    } else {
        None
    };
    // A person's own address is confirmed with an emailed code through the
    // same mail setting, whatever the ways in (owner ruling 2026-10-22).
    let contact_codes = match (&email, env(crate::mail::KIND_ENV)) {
        (Some(p), _) => Some(p.clone()),
        (None, Some(_)) => Some(
            crate::email_code::EmailCodePolicy::from_vars(&env)
                .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?,
        ),
        (None, None) => None,
    };
    let email_required = crate::contact_email::Requirement::from_vars(&env).map_err(|detail| {
        BootRefusal::Invalid {
            var: crate::contact_email::REQUIRED_ENV,
            detail,
        }
    })?;
    let security_level =
        crate::security_level::SecurityLevel::from_vars(&env).map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::security_level::ENV,
                detail,
            }
        })?;
    let email_change_touch =
        crate::contact_email::touch_from_vars(&env, security_level).map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::contact_email::TOUCH_ENV,
                detail,
            }
        })?;
    if !email_required.is_off() && contact_codes.is_none() {
        return Err(BootRefusal::Invalid {
            var: crate::contact_email::REQUIRED_ENV,
            detail: format!(
                "nobody could confirm an address, because this deployment sends no mail; set \
                 {} (smtp, resend or sendgrid), or {}=off",
                crate::mail::KIND_ENV,
                crate::contact_email::REQUIRED_ENV
            ),
        });
    }
    Ok(Contact {
        email,
        contact_codes,
        email_required,
        email_change_touch,
    })
}

/// What [`sessions_from_env`] reads.
struct Sessions {
    session_secs: u64,
    session_max_secs: u64,
    remember: crate::renewal::RememberConfig,
    session_layers: crate::session_policy::Deployment,
}

/// The session lengths, staying signed in, and the session layers.
fn sessions_from_env() -> Result<Sessions, BootRefusal> {
    let env = |k: &str| std::env::var(k).ok();
    let session_secs: u64 = parsed(
        "ORDO_SESSION_SECS",
        ordo_identity::session::DEFAULT_SESSION_SECS,
    )?;
    let session_max_secs: u64 = parsed(
        "ORDO_SESSION_MAX_SECS",
        ordo_identity::session::DEFAULT_SESSION_MAX_SECS,
    )?;
    if session_secs == 0 {
        return Err(BootRefusal::Invalid {
            var: "ORDO_SESSION_SECS",
            detail: format!(
                "a token that expires at the instant it is minted authenticates nobody; \
                 unset it for the default, {}",
                ordo_identity::session::DEFAULT_SESSION_SECS
            ),
        });
    }
    if session_max_secs < session_secs {
        return Err(BootRefusal::Invalid {
            var: "ORDO_SESSION_MAX_SECS",
            detail: format!(
                "a ceiling of {session_max_secs}s below the token life of {session_secs}s \
                 would clip every token at the ceiling and make the shorter value the real \
                 session length"
            ),
        });
    }
    let remember = crate::renewal::from_vars(&env)
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let session_layers = crate::session_policy::Deployment::from_vars(
        &env,
        session_secs,
        session_max_secs,
        remember,
    )
    .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    Ok(Sessions {
        session_secs,
        session_max_secs,
        remember,
        session_layers,
    })
}

/// `ORDO_AUTH_PROVISIONING`: whether a new person is onboarded at once.
fn auto_onboard_from_env() -> Result<bool, BootRefusal> {
    Ok(match std::env::var("ORDO_AUTH_PROVISIONING").as_deref() {
        Ok("auto-onboard") => true,
        Ok("invite-only") | Err(_) => false,
        Ok(other) => {
            return Err(BootRefusal::Invalid {
                var: "ORDO_AUTH_PROVISIONING",
                detail: format!("`{other}` is not a policy (invite-only | auto-onboard)"),
            })
        }
    })
}

/// Tenant-owned providers: the public address their sign-in returns to,
/// when they are on.
fn tenant_providers_from_env(
    returns: &Option<ordo_identity::origin::OriginList>,
) -> Result<Option<String>, BootRefusal> {
    let env = |k: &str| std::env::var(k).ok();
    // Tenant-owned providers (`plan-tenant-providers.md`): off by default.
    // On, they need the same two addresses a deployment connection does.
    Ok(
        if crate::tenant_providers::enabled_from_vars(&env).map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::tenant_providers::SETTING,
                detail,
            }
        })? {
            let public_url = required(
                "ORDO_PUBLIC_URL",
                "a tenant's provider returns the browser to \
             <ORDO_PUBLIC_URL>/auth/callback/t/<tenant>/<name>",
            )?;
            if !public_url.starts_with("https://") {
                return Err(BootRefusal::Invalid {
                    var: "ORDO_PUBLIC_URL",
                    detail: "the address providers return the browser to must be https://".into(),
                });
            }
            if returns.is_none() {
                return Err(BootRefusal::Missing {
                    var: "ORDO_AUTH_RETURN_URLS",
                    why: "a tenant's provider ends its sign-in by sending the browser back to the \
                      app, and only to an address listed here"
                        .into(),
                });
            }
            Some(public_url)
        } else {
            None
        },
    )
}

/// `ORDO_AUTH_PROVIDER_CA_FILE`: a PEM file of extra trust anchors for the
/// outside sign-in providers (OAuth2 and OIDC, the deployment's and each
/// tenant's). Unset, the public root program alone. Set, the public program
/// plus every certificate in the file. A file that cannot be read or holds no
/// usable certificate refuses the boot by name. Certificate validation stays
/// on either way.
pub fn provider_roots(
    env: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&str) -> std::io::Result<Vec<u8>>,
) -> Result<ordo_egress::TlsRoots, BootRefusal> {
    const VAR: &str = "ORDO_AUTH_PROVIDER_CA_FILE";
    let Some(path) = env(VAR)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        return Ok(ordo_egress::TlsRoots::webpki());
    };
    let pem = read(&path).map_err(|e| BootRefusal::Invalid {
        var: VAR,
        detail: format!(
            "could not be read ({}); unset it to trust the public root program alone",
            e.kind()
        ),
    })?;
    ordo_egress::TlsRoots::webpki_and_pem(&pem).map_err(|detail| BootRefusal::Invalid {
        var: VAR,
        detail: format!("{detail}; it names a PEM file of CA certificates"),
    })
}

/// Build the relying party from the environment, when `passkey` is a method.
///
/// | Variable | Required | Meaning |
/// |---|---|---|
/// | `ORDO_APEX_DOMAIN` | yes | the RP id |
/// | `ORDO_AUTH_ORIGINS` | yes | origins under the RP id that may run a ceremony |
/// | `ORDO_AUTH_RELATED_ORIGINS` | no | origins on **other** domains (Related Origin Requests) |
/// | `ORDO_AUTH_RP_NAME` | no | the name an authenticator shows; default the RP id |
/// | `ORDO_AUTH_USER_VERIFICATION` | no | `required` (default) or `preferred` |
///
/// The origins are not derived from `ORDO_CORS_ORIGINS`. They answer a
/// different question: which page may run a WebAuthn ceremony, and not which
/// page may call the door. The owner ruled (2026-09-29) that passkeys may be
/// used on more than one address, so this is its own setting, and an address
/// on another domain is an explicit option, not a widening of the first.
fn relying_party_from_env(wildcards: bool) -> Result<ordo_identity::RelyingParty, BootRefusal> {
    use ordo_identity::UserVerification;
    let apex = required(
        "ORDO_APEX_DOMAIN",
        "passkey needs a relying-party id; changing it later strands every enrolled passkey",
    )?;
    let list = |var: &'static str| -> Vec<String> {
        std::env::var(var)
            .unwrap_or_default()
            .split(',')
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .collect()
    };
    let raw = required(
        "ORDO_AUTH_ORIGINS",
        "passkey needs the origins that may run a ceremony, for example https://app.example.com",
    )?;
    let origins: Vec<String> = raw
        .split(',')
        .map(|o| o.trim().to_string())
        .filter(|o| !o.is_empty())
        .collect();
    let refs: Vec<&str> = origins.iter().map(String::as_str).collect();
    let invalid = |var: &'static str| {
        move |e: ordo_identity::RelyingPartyError| BootRefusal::Invalid {
            var,
            detail: e.to_string(),
        }
    };
    let mut rp = ordo_identity::RelyingParty::with_wildcards(apex.trim(), &refs, wildcards)
        .map_err(|e| {
            // The apex and the origins are one construction; name the variable
            // the text is about.
            let var = match e {
                ordo_identity::RelyingPartyError::InvalidRpId { .. } => "ORDO_APEX_DOMAIN",
                _ => "ORDO_AUTH_ORIGINS",
            };
            let hint = match e {
                ordo_identity::RelyingPartyError::OriginNotUnderRpId { .. } => {
                    "; an address on another domain is `ORDO_AUTH_RELATED_ORIGINS`, and it \
                 needs `/.well-known/webauthn` published on the relying party's domain"
                }
                _ => "",
            };
            BootRefusal::Invalid {
                var,
                detail: format!("{e}{hint}"),
            }
        })?;
    let related = list("ORDO_AUTH_RELATED_ORIGINS");
    if !related.is_empty() {
        let refs: Vec<&str> = related.iter().map(String::as_str).collect();
        rp = rp
            .with_related_origins(&refs)
            .map_err(invalid("ORDO_AUTH_RELATED_ORIGINS"))?;
    }
    if let Ok(name) = std::env::var("ORDO_AUTH_RP_NAME") {
        if !name.trim().is_empty() {
            rp = rp.with_name(name.trim());
        }
    }
    match std::env::var("ORDO_AUTH_USER_VERIFICATION").as_deref() {
        Ok("required") | Err(_) => {}
        Ok("preferred") => rp = rp.with_user_verification(UserVerification::Preferred),
        Ok(other) => {
            return Err(BootRefusal::Invalid {
                var: "ORDO_AUTH_USER_VERIFICATION",
                detail: format!("`{other}` is not a setting (required | preferred)"),
            })
        }
    }
    Ok(rp)
}

pub(super) fn required(var: &'static str, why: &str) -> Result<String, BootRefusal> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(BootRefusal::Missing {
            var,
            why: why.to_string(),
        }),
    }
}

/// One refinement size limit as the boot reads it (`refinement-default` ask
/// 6). Unset is the default. A value that is not a number, or is 0, refuses
/// the boot, and the refusal names the variable and its default, as the
/// owner asked: a limit of 0 would refuse every refinement, and refinement
/// has no off switch (ruled 2026-10-05).
fn refine_limit(
    var: &'static str,
    raw: Option<&str>,
    default: usize,
) -> Result<usize, BootRefusal> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let limit: usize = raw.trim().parse().map_err(|_| BootRefusal::Invalid {
        var,
        detail: format!("`{raw}` is not a number; unset it for the default, {default}"),
    })?;
    if limit == 0 {
        return Err(BootRefusal::Invalid {
            var,
            detail: format!(
                "a limit of 0 refuses every refinement, and refinement has no off switch; \
                 unset it for the default, {default}"
            ),
        });
    }
    Ok(limit)
}

/// One of the `json` document limits (28b): a positive number, or unset
/// for the default.
fn json_limit(var: &'static str, raw: Option<&str>, default: usize) -> Result<usize, BootRefusal> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let limit: usize = raw.trim().parse().map_err(|_| BootRefusal::Invalid {
        var,
        detail: format!("`{raw}` is not a number; unset it for the default, {default}"),
    })?;
    if limit == 0 {
        return Err(BootRefusal::Invalid {
            var,
            detail: format!(
                "a limit of 0 refuses every json document; unset it for the default, {default}"
            ),
        });
    }
    Ok(limit)
}

pub(super) fn parsed<T: std::str::FromStr + std::fmt::Display>(
    var: &'static str,
    default: T,
) -> Result<T, BootRefusal> {
    match std::env::var(var) {
        Err(_) => Ok(default),
        Ok(v) => v.trim().parse().map_err(|_| BootRefusal::Invalid {
            var,
            detail: format!("`{v}` is not a number; unset it for the default, {default}"),
        }),
    }
}

impl RuntimeConfig {
    /// `ORDO_CORS_ORIGINS`: a list of exact origins, or `None` when it is
    /// unset. A malformed entry and `*` refuse the boot, so a mistyped origin
    /// is not silently dropped and found by a browser page as a discarded
    /// answer (14g). Public so `ordo dev` reads it the way a server does.
    pub fn cors_from_env() -> Result<Option<ordo_api::cors::CorsPolicy>, BootRefusal> {
        match std::env::var("ORDO_CORS_ORIGINS") {
            Err(_) => Ok(None),
            Ok(list) => {
                let wildcards = wildcards_from_env()?;
                ordo_api::cors::CorsPolicy::parse_with(&list, wildcards).map_err(|detail| {
                    BootRefusal::Invalid {
                        var: "ORDO_CORS_ORIGINS",
                        detail,
                    }
                })
            }
        }
    }

    /// `ORDO_AUTH_METHODS` and its companions (`ORDO_APEX_DOMAIN`,
    /// `ORDO_AUTH_ORIGINS`, `ORDO_AUTH_PROVISIONING`, the session lengths):
    /// `None` when no method is named. Public so `ordo dev` reads them the
    /// way a server does.
    pub fn auth_from_env() -> Result<Option<AuthConfig>, BootRefusal> {
        match std::env::var("ORDO_AUTH_METHODS") {
            Ok(v) if !v.trim().is_empty() => Ok(Some(auth_from_env(&v)?)),
            _ => Ok(None),
        }
    }

    /// Read and validate the environment. **No I/O**, so every refusal
    /// here happens before the first dial.
    pub fn from_env() -> Result<RuntimeConfig, BootRefusal> {
        let pg = database_from_env()?;
        let (addr, shutdown_grace) = socket_from_env()?;

        // ── the space ──
        let space = SpaceId(required(
            "ORDO_SPACE",
            "a deployment whose tenant is named `conformance` is not a deployment",
        )?);

        // ── custody ──
        let (custody, tightened) = custody_from_env()?;

        // ── the tenant credential provider (18d T3, 18e U4) ──
        //
        // Read here, beside custody, because a wrong or malformed mount is
        // the same class of mistake and should cost the same thing: a
        // refused boot in milliseconds rather than a dial that reaches a
        // target it should never have touched. See `ordo_exec::creds`'s
        // module doc for the shape and every rule it enforces.
        let credentials = credentials_from_env()?;

        // ── every tenant has a database of its own (ruled 2026-09-25, 2026-10-06) ──
        //
        // `ORDO_PG_ROUTING` chose between serving every space from the
        // deployment's one database and giving each tenant its own. The
        // first contradicts the ruling, so the setting is gone and the
        // second is the only behaviour. A deployment that still sets it is
        // told: `attached` asked for what it now gets, so it boots with a
        // warning; anything else asked for what no longer exists, so it
        // refuses rather than serve differently from what was configured.
        legacy_routing(std::env::var("ORDO_PG_ROUTING").ok().as_deref())?;
        default_tenant_credential_is_answerable(credentials.is_some())?;

        let blob_routing = blob_routing_from_env(&credentials)?;

        let (token_secret, page_key) = door_secrets_from_env()?;
        let Features {
            checkpoint,
            security_checkpoint,
            apex_domain,
            cors,
            blob,
            exit_bundles,
            import_bundles,
        } = features_from_env()?;
        let (replica, usage_flush_secs) = usage_flush_from_env()?;
        let Policies {
            presence,
            pausing,
            version_moves,
            delegable,
            access_template,
            recovery,
            second_factor,
        } = policies_from_env()?;
        let usage_rollup_secs: u64 = parsed("ORDO_USAGE_ROLLUP_SECS", 3600u64)?;
        if usage_rollup_secs == 0 {
            return Err(BootRefusal::Invalid {
                var: "ORDO_USAGE_ROLLUP_SECS",
                detail: "a zero-second rollup never sleeps between ticks".into(),
            });
        }

        // ── the authentication surface ──
        //
        // Off unless asked for, and the census says so: a deployment that
        // verifies tokens minted elsewhere is a legitimate shape, and it is
        // what every deployment built from this source was until now.
        let auth = Self::auth_from_env()?;

        let Accounts {
            deployment_owners,
            provisioning,
            mail,
            sync,
        } = accounts_from_env()?;

        Ok(RuntimeConfig {
            pg,
            blob_routing,
            addr,
            shutdown_grace,
            space,
            custody,
            tightened,
            token_secret,
            page_key,
            checkpoint,
            security_checkpoint,
            apex_domain,
            cors,
            blob,
            exit_bundles,
            import_bundles,
            replica,
            usage_flush: Duration::from_secs(usage_flush_secs),
            usage_rollup: Duration::from_secs(usage_rollup_secs),
            sync,
            auth,
            credentials,
            presence,
            pausing,
            version_moves,
            delegable,
            access_template,
            deployment_owners,
            provisioning,
            recovery,
            second_factor,
            mail,
        })
    }
}

// ── the groups `RuntimeConfig::from_env` reads, in its order ─────────────

/// The database settings [`pg_connection_from_env`] reads first.
struct PgConnection {
    host: String,
    user: String,
    db: String,
    port: u16,
    schema: String,
    size: usize,
    acquire_ms: u64,
}

/// The database: the connection, every pool and statement limit checked
/// before the dial, and the pool's config.
fn database_from_env() -> Result<PoolConfig, BootRefusal> {
    let PgConnection {
        host,
        user,
        db,
        port,
        schema,
        size,
        acquire_ms,
    } = pg_connection_from_env()?;
    check_pool_limits()?;
    check_apply_and_live()?;
    check_request_limits()?;
    let reserve: usize = parsed("ORDO_PG_SPACE_RESERVE", 0)?;
    if reserve >= size {
        return Err(BootRefusal::Invalid {
            var: "ORDO_PG_SPACE_RESERVE",
            detail: format!(
                "a reserve of {reserve} on a pool of {size} leaves nothing for the \
                     space that asked; it is connections held out of ONE space's reach, \
                     not out of the pool"
            ),
        });
    }
    // The password is read by `PoolConfig::from_env` (both the variable
    // and the `_FILE` form), because that is where the field lives and
    // a second reader is a second thing to keep in step.
    let pg = PoolConfig {
        host,
        port,
        user,
        db,
        size,
        acquire_timeout: Duration::from_millis(acquire_ms),
        password: PoolConfig::from_env().password,
        schema,
    };
    Ok(pg)
}

/// Where the database is and how big its pool is.
fn pg_connection_from_env() -> Result<PgConnection, BootRefusal> {
    // ── the database ──
    //
    // Host, user and database refuse rather than default, because
    // `PoolConfig::from_env`'s defaults are a laptop's: a Unix socket
    // directory under `/tmp`, a throwaway cluster's non-default port,
    // and a test database's name. Inheriting any of them in a server is
    // how a deployment ends up pointed at nothing.
    let host = required(
        "ORDO_PG_HOST",
        "the pool would otherwise default to a socket directory on a laptop",
    )?;
    let user = required("ORDO_PG_USER", "a server has no default database user")?;
    let db = required(
        "ORDO_PG_DB",
        "`ordo_conformance` is a test database's name, not a default",
    )?;
    let port: u16 = parsed("ORDO_PG_PORT", 5432)?;
    // Every on/off setting read with `ordo_env::switch_on` is checked
    // here first, so a value that is neither on nor off refuses the boot
    // by name rather than being read as off (PR 59 finding).
    for name in SWITCH_SETTINGS {
        ordo_env::switch(name, false)
            .map_err(|detail| BootRefusal::Invalid { var: name, detail })?;
    }
    // The schema the deployment's tables live in (`ORDO_PG_SCHEMA`,
    // `public` when unset). Read once, here, and carried by the pool's
    // config: every connection is dialled into it and every catalog
    // read asks the pool for it.
    let schema = ordo_exec::schema_from_env();
    ordo_exec::check_schema_name(&schema).map_err(|detail| BootRefusal::Invalid {
        var: ordo_exec::SCHEMA_ENV,
        detail,
    })?;
    // The password, or the file that holds it (`ordo_env::secret`).
    // Read here so an unreadable file refuses before the dial;
    // `PoolConfig::from_env` reads it again for the pool.
    ordo_env::secret("ORDO_PG_PASSWORD").map_err(|e| BootRefusal::Invalid {
        var: "ORDO_PG_PASSWORD_FILE",
        detail: e.to_string(),
    })?;
    let size: usize = parsed("ORDO_PG_POOL_SIZE", PoolConfig::from_env().size)?;
    if size == 0 {
        return Err(BootRefusal::Invalid {
            var: "ORDO_PG_POOL_SIZE",
            detail: format!(
                "a pool of zero connections serves nothing; unset it for the default, {}",
                PoolConfig::from_env().size
            ),
        });
    }
    let acquire_ms: u64 = parsed("ORDO_PG_ACQUIRE_TIMEOUT_MS", 2000)?;
    Ok(PgConnection {
        host,
        user,
        db,
        port,
        schema,
        size,
        acquire_ms,
    })
}

/// The pool's limits, read where the pool is built and refused here.
fn check_pool_limits() -> Result<(), BootRefusal> {
    // How the bound is **divided** (20a) is read by
    // `ordo_exec::PoolLimits::from_env` at `Pool::connect`, where the
    // fields live. What happens here is the refusal: a library treats
    // an unparseable value as absent, which is right for a library and
    // wrong for a server, where `ORDO_PG_STATEMENT_TIMEOUT_MS=30s`
    // would quietly mean the thirty second default by luck and a
    // misread reserve would quietly mean none.
    let _: u64 = parsed("ORDO_PG_STATEMENT_TIMEOUT_MS", 30_000)?;
    // How long an idle connection is kept (25g), read by
    // `PoolLimits::from_env` and by the invalidation bus for how long a
    // database keeps its listener. Refused here for the reason above.
    let _: u64 = parsed("ORDO_PG_IDLE_SECS", 30)?;
    // Whether a busy store pool also logs Postgres's view of it, read
    // at `assemble_program`. Refused here so a misspelt `of` is not
    // quietly `on`.
    ordo_exec::incident::snapshot_enabled(
        std::env::var(ordo_exec::incident::SNAPSHOT_ENV)
            .ok()
            .as_deref(),
    )
    .map_err(|detail| BootRefusal::Invalid {
        var: ordo_exec::incident::SNAPSHOT_ENV,
        detail,
    })?;
    // How a write that lost a serialization race is tried again, read
    // by `PoolLimits::from_env`, which clamps. Refused here naming the
    // range, so a value out of it is never silently changed.
    let env = |k: &str| std::env::var(k).ok();
    bounded_setting(
        &env,
        ordo_exec::WRITE_RETRIES_ENV,
        u64::from(ordo_exec::PoolLimits::DEFAULT_WRITE_RETRIES),
        0,
        u64::from(ordo_exec::PoolLimits::MAX_WRITE_RETRIES),
    )?;
    bounded_setting(
        &env,
        ordo_exec::WRITE_RETRY_MAX_ENV,
        ordo_exec::PoolLimits::DEFAULT_WRITE_RETRY_MAX.as_millis() as u64,
        1,
        ordo_exec::PoolLimits::MAX_WRITE_RETRY_MAX_MS,
    )?;
    // How long a write waits to hold up others, and may do so. The same.
    let (wait, most, erase) = (
        ordo_exec::PoolLimits::WRITE_ALONE_WAIT_MS,
        ordo_exec::PoolLimits::WRITE_ALONE_MAX_SECS,
        ordo_exec::PoolLimits::ERASE_WAIT_SECS,
    );
    bounded_setting(
        &env,
        ordo_exec::WRITE_ALONE_WAIT_ENV,
        ordo_exec::PoolLimits::DEFAULT_WRITE_ALONE_WAIT.as_millis() as u64,
        *wait.start(),
        *wait.end(),
    )?;
    bounded_setting(
        &env,
        ordo_exec::WRITE_ALONE_MAX_ENV,
        ordo_exec::PoolLimits::DEFAULT_WRITE_ALONE_MAX.as_secs(),
        *most.start(),
        *most.end(),
    )?;
    bounded_setting(
        &env,
        ordo_exec::ERASE_WAIT_ENV,
        ordo_exec::PoolLimits::DEFAULT_ERASE_WAIT.as_secs(),
        *erase.start(),
        *erase.end(),
    )?;
    // The door's store pool, read at `assemble_program`. Refused here
    // naming the range.
    store_pool_config(&env, &PoolConfig::from_env())?;
    // The longest `matches` pattern a statement runs, read by
    // `ordo_exec::regex_max_len`, which clamps. Refused here naming
    // the range.
    bounded_setting(
        &env,
        ordo_exec::REGEX_MAX_LEN_ENV,
        ordo_plan::REGEX_MAX_LEN_DEFAULT as u64,
        1,
        ordo_exec::REGEX_MAX_LEN_MAX as u64,
    )?;
    // How many tenant databases the boot pass, the sweeps and a deploy
    // dial at once; read by `ordo_exec::route::AttachedPools::new`,
    // which clamps. Refused here naming the range.
    bounded_setting(
        &env,
        ordo_exec::route::TENANT_DIAL_CONCURRENCY_ENV,
        ordo_exec::route::TENANT_DIAL_CONCURRENCY_DEFAULT as u64,
        1,
        ordo_exec::route::TENANT_DIAL_CONCURRENCY_MAX as u64,
    )?;
    // How long a walker waits for a free dial slot before its step for
    // that tenant fails; read by `AttachedPools::new`, which clamps.
    // Refused here naming the range and the default.
    bounded_setting(
        &env,
        ordo_exec::route::TENANT_DIAL_WAIT_MS_ENV,
        ordo_exec::route::TENANT_DIAL_WAIT_DEFAULT.as_millis() as u64,
        1,
        ordo_exec::route::TENANT_DIAL_WAIT_MAX_MS,
    )?;
    Ok(())
}

/// The schema apply's lock settings, safe changes, orphans, and the live
/// stream's limits.
fn check_apply_and_live() -> Result<(), BootRefusal> {
    // How long a schema statement waits for its lock, and how the apply
    // tries again (27d, `plan-evolution-plans.md` §3.7): read by
    // `schema_apply::LockPolicy::from_env` where the apply runs.
    // Refused here for the reason above.
    let _: u64 = parsed(
        "ORDO_APPLY_LOCK_TIMEOUT_MS",
        crate::schema_apply::LOCK_TIMEOUT_MS,
    )?;
    let _: u32 = parsed("ORDO_APPLY_LOCK_RETRIES", crate::schema_apply::LOCK_RETRIES)?;
    let _: u64 = parsed(
        "ORDO_APPLY_LOCK_BACKOFF_MS",
        crate::schema_apply::LOCK_BACKOFF_MS,
    )?;
    // Whether `ordo apply` makes safe additive changes itself. Refused
    // here when the value is not a switch, and naming the setting.
    if let Ok(v) = std::env::var(crate::schema_apply::SAFE_CHANGES_SETTING) {
        if crate::schema_apply::safe_changes_value(Some(&v)).is_none() {
            return Err(BootRefusal::Invalid {
                var: crate::schema_apply::SAFE_CHANGES_SETTING,
                detail: format!("`{v}` is not on or off; unset it for the default, on"),
            });
        }
    }
    // `orphans.drop_after`: an orphan's drop date, in days.
    if let Ok(v) = std::env::var(ordo_exec::orphans::drop_after_var()) {
        if ordo_exec::orphans::drop_after_value(Some(&v)).is_none() {
            return Err(BootRefusal::Invalid {
                var: ordo_exec::orphans::drop_after_var(),
                detail: format!(
                    "`{v}` is not a number of days, such as `30` or `30d`; unset it for \
                         the default, {}",
                    ordo_exec::orphans::DROP_AFTER_DEFAULT_DAYS
                ),
            });
        }
    }
    // The shared live stream's idle window and read cap (27s), read by
    // `ordo_api::LiveSettings::from_env` where the door is built.
    // Refused here for the reason above, and a cap of zero refuses too:
    // a stream that admits no read serves nothing.
    let _: u64 = parsed(
        "ORDO_LIVE_IDLE_CLOSE_SECS",
        ordo_api::live::DEFAULT_IDLE_CLOSE_SECS,
    )?;
    let live_reads: usize = parsed(
        "ORDO_LIVE_MAX_READS",
        ordo_api::live::DEFAULT_MAX_READS_PER_STREAM,
    )?;
    if live_reads == 0 {
        return Err(BootRefusal::Invalid {
            var: "ORDO_LIVE_MAX_READS",
            detail: "a live stream that carries no reads serves nothing".into(),
        });
    }
    // How often a quiet feed asks the door again, read by
    // `ordo_api::LiveSettings::from_env`. Outside its bounds refuses:
    // 0 would spin, and past an hour a logout leaves a feed open too
    // long.
    let recheck: u64 = parsed(
        "ORDO_LIVE_RECHECK_SECS",
        ordo_api::live::DEFAULT_RECHECK_SECS,
    )?;
    let (lo, hi) = ordo_api::live::RECHECK_SECS_BOUNDS;
    if !(lo..=hi).contains(&recheck) {
        return Err(BootRefusal::Invalid {
            var: "ORDO_LIVE_RECHECK_SECS",
            detail: format!(
                "`{recheck}` is outside {lo} to {hi}; unset it for the default, {}",
                ordo_api::live::DEFAULT_RECHECK_SECS
            ),
        });
    }
    Ok(())
}

/// A refinement's limits, a person's own download, and a `json` document's
/// limits.
fn check_request_limits() -> Result<(), BootRefusal> {
    // A refinement's size limits (`refinement-default` ask 6), read by
    // `ordo_api::RefineLimits::from_env` where the door is built.
    // Refused here for the reason above. Zero refuses too: a limit of
    // no conditions, or an `in` of no values, turns the feature off,
    // and refinement has no off switch (ruled 2026-10-05).
    for (var, default) in [
        (
            "ORDO_REFINE_MAX_CONDITIONS",
            ordo_api::refine::DEFAULT_MAX_CONDITIONS,
        ),
        (
            "ORDO_REFINE_MAX_IN_VALUES",
            ordo_api::refine::DEFAULT_MAX_IN_VALUES,
        ),
        ("ORDO_REFINE_MAX_LIMIT", ordo_api::refine::DEFAULT_MAX_LIMIT),
    ] {
        refine_limit(var, std::env::var(var).ok().as_deref(), default)?;
    }
    // A person's own download (owner ruling 2026-10-22), read by
    // `ordo_api::download::DownloadLimits::from_env` where the door is
    // built. Refused here for the reason above.
    ordo_api::download::DownloadLimits::parse(
        std::env::var("ORDO_OWN_DOWNLOAD_PER_HOUR").ok().as_deref(),
        std::env::var("ORDO_OWN_DOWNLOAD_MAX_BYTES").ok().as_deref(),
    )
    .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    // A `json` document's size and depth limits (28b), read by
    // `ordo_api::json::limits` where the door is built. Refused here
    // for the reason above; zero refuses too, since a limit of nothing
    // would refuse every document.
    for (var, default) in [
        ("ORDO_JSON_MAX_BYTES", ordo_api::json::DEFAULT_MAX_BYTES),
        ("ORDO_JSON_MAX_DEPTH", ordo_api::json::DEFAULT_MAX_DEPTH),
    ] {
        json_limit(var, std::env::var(var).ok().as_deref(), default)?;
    }
    Ok(())
}

/// The socket the door listens on, and the shutdown grace.
fn socket_from_env() -> Result<(SocketAddr, Duration), BootRefusal> {
    // ── the socket ──
    //
    // Loopback by default: a `cargo run` must not put a door on the
    // network. Exposure is a deliberate line in a manifest.
    let addr_text = std::env::var("ORDO_HOST_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let addr: SocketAddr = addr_text.parse().map_err(|_| BootRefusal::Invalid {
        var: "ORDO_HOST_ADDR",
        detail: format!("`{addr_text}` is not an address:port"),
    })?;
    let shutdown_grace = Duration::from_secs(parsed("ORDO_SHUTDOWN_GRACE_SECS", 30u64)?);
    Ok((addr, shutdown_grace))
}

/// Which store this deployment serves bytes through.
fn blob_routing_from_env(
    credentials: &Option<Arc<ordo_exec::creds::Dir>>,
) -> Result<BlobRouting, BootRefusal> {
    // ── which store this deployment serves bytes through (18e U5) ──
    //
    // Explicit, and both halves of the argument carry: a deployment that meant `attached` and
    // mistyped gets a refusal rather than a silent demotion to the
    // one bucket, and `attached` with no credential provider refuses
    // because an attachment names a credential label and never a key.
    //
    // The second half is what makes the refusal worth its own line
    // rather than being left to the first upload. Without a provider
    // every attached tenant resolves to a bucket this node holds no
    // material for, so the node would come up, report ready, and fail
    // one upload at a time, and an upload has already consumed the
    // client's bytes by the time it fails, which is §3 B-K3's reason
    // for reading the whole credential directory at boot in the first
    // place.
    //
    Ok(
        match std::env::var("ORDO_BLOB_ROUTING")
            .unwrap_or_else(|_| "single".into())
            .trim()
        {
            "single" => BlobRouting::Single,
            "attached" if credentials.is_none() => {
                return Err(BootRefusal::Invalid {
                    var: "ORDO_BLOB_ROUTING",
                    detail: "`attached` needs a credential provider: set \
                             ORDO_TENANT_CREDENTIALS=dir and ORDO_TENANT_CREDENTIALS_DIR. \
                             Without one every attached tenant resolves to a bucket this \
                             node holds no key pair for"
                        .into(),
                })
            }
            "attached" => BlobRouting::Attached,
            other => {
                return Err(BootRefusal::Invalid {
                    var: "ORDO_BLOB_ROUTING",
                    detail: format!("`{other}` is not a routing mode (single | attached)"),
                })
            }
        },
    )
}

/// The door's two secrets: the token key and the page key.
fn door_secrets_from_env() -> Result<([u8; 32], PageKey), BootRefusal> {
    // ── the door's two secrets ──
    let token_secret = ordo_identity::TokenKey::secret_from_env().map_err(|e| match e {
        ordo_identity::TokenKeyError::Missing => BootRefusal::Missing {
            var: "ORDO_TOKEN_KEY",
            why: "a defaulted token key means every deployment built from this source \
                          can mint tokens every other one accepts; set it, or set \
                          ORDO_TOKEN_KEY_FILE to a file that holds it"
                .into(),
        },
        ordo_identity::TokenKeyError::Malformed => BootRefusal::Invalid {
            var: "ORDO_TOKEN_KEY",
            detail: "must be 64 hex characters (openssl rand -hex 32)".into(),
        },
        ordo_identity::TokenKeyError::File(why) => BootRefusal::Invalid {
            var: "ORDO_TOKEN_KEY_FILE",
            detail: why,
        },
        other => BootRefusal::Invalid {
            var: "ORDO_TOKEN_KEY",
            detail: other.to_string(),
        },
    })?;
    let page_key = PageKey::from_env().map_err(|e| match e {
        ordo_api::PageKeyError::Missing => BootRefusal::Missing {
            var: "ORDO_PAGE_KEY",
            why: "a shared page key makes a cursor minted in one deployment valid in \
                      another; set it, or set ORDO_PAGE_KEY_FILE to a file that holds it"
                .into(),
        },
        ordo_api::PageKeyError::Malformed => BootRefusal::Invalid {
            var: "ORDO_PAGE_KEY",
            detail: "must be 64 hex characters (openssl rand -hex 32)".into(),
        },
        ordo_api::PageKeyError::File(why) => BootRefusal::Invalid {
            var: "ORDO_PAGE_KEY_FILE",
            detail: why,
        },
        other => BootRefusal::Invalid {
            var: "ORDO_PAGE_KEY",
            detail: other.to_string(),
        },
    })?;
    Ok((token_secret, page_key))
}

/// What [`features_from_env`] reads.
struct Features {
    checkpoint: Option<ordo_commandlog::sign::Ed25519Signer>,
    security_checkpoint: bool,
    apex_domain: Option<String>,
    cors: Option<ordo_api::cors::CorsPolicy>,
    blob: Option<BlobBinding>,
    exit_bundles: Option<std::path::PathBuf>,
    import_bundles: Option<std::path::PathBuf>,
}

/// The signing keys, the apex domain, CORS, the blob store and the exit
/// ops.
fn features_from_env() -> Result<Features, BootRefusal> {
    // ── the signing keys: refuse the FEATURE, not the boot ──
    let checkpoint = ordo_commandlog::sign::Ed25519Signer::from_env().ok();
    let security_checkpoint = ordo_secevent::security_signer_from_env().is_ok();

    // `ORDO_APEX_DOMAIN` is read, recorded, and not acted on. Two
    // documents say the host binary should refuse to start without it;
    // no passkey provider is wired, so a binary that refused over a
    // missing RP id would be refusing on behalf of a feature it does
    // not have. **The refusal belongs to the increment that mounts the
    // passkey endpoints** — a control ships with its producer.
    let apex_domain = std::env::var("ORDO_APEX_DOMAIN").ok();

    // ── CORS ──
    //
    // A list of exact origins, or nothing. A malformed entry and `*`
    // refuse the boot: a mistyped origin that was silently dropped
    // would be discovered by a browser page as a discarded answer,
    // which is the failure 14g exists to end.
    let cors = RuntimeConfig::cors_from_env()?;

    // ── the blob store ──
    //
    // Syntax here; *necessity* at load. See `blob_from_env`.
    let blob = blob_from_env()?;

    // ── the exit ops ──
    //
    // Refuse the FEATURE when unset, like the checkpoint key: a
    // deployment with nowhere to write a bundle serves no export, and
    // the census names the variable. A value that is set and unusable
    // is a refusal of the BOOT, because an operator who set it meant
    // the feature to be on.
    let exit_bundles = exit_bundles_from_env()?;
    let import_bundles = import_bundles_from_env()?;
    Ok(Features {
        checkpoint,
        security_checkpoint,
        apex_domain,
        cors,
        blob,
        exit_bundles,
        import_bundles,
    })
}

/// The metering ledger's replica id and flush period.
fn usage_flush_from_env() -> Result<(String, u64), BootRefusal> {
    // ── the metering ledger (17n): identity and the two cadences ──
    //
    // Both periods are tuning knobs with a stated default, never a
    // refused boot when unset — the same posture `ORDO_PG_POOL_SIZE`
    // takes above. `parsed` already refuses a value that is set and
    // does not parse, which is the owner's ruling: configurable, and a
    // malformed value refuses rather than silently falling back.
    let replica = match std::env::var("ORDO_REPLICA_ID") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => random_replica_id(),
    };
    let usage_flush_secs: u64 = parsed("ORDO_USAGE_FLUSH_SECS", 60u64)?;
    if usage_flush_secs == 0 {
        return Err(BootRefusal::Invalid {
            var: "ORDO_USAGE_FLUSH_SECS",
            detail: "a zero-second flush never sleeps between ticks".into(),
        });
    }
    Ok((replica, usage_flush_secs))
}

/// What [`policies_from_env`] reads.
struct Policies {
    presence: crate::presence::PresencePolicy,
    pausing: crate::pause::PausePolicy,
    version_moves: crate::revoked_moves::MovePolicy,
    delegable: crate::delegable::DelegablePolicy,
    access_template: crate::access_template::AccessTemplate,
    recovery: crate::recovery::RecoveryPolicy,
    second_factor: crate::second_factors::SecondFactorConfig,
}

/// Presence, pausing, version moves, delegation, the access template,
/// recovery and the second step.
fn policies_from_env() -> Result<Policies, BootRefusal> {
    // Which platform ops require presence, checked against the ops that
    // exist so a misspelt exemption refuses the boot instead of leaving
    // the op requiring presence while its owner believes it does not.
    let presence = {
        let known: Vec<String> = crate::platform_ops::specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        let reads = crate::presence::reads_from_env().map_err(|detail| BootRefusal::Invalid {
            var: crate::presence::READS_ENV,
            detail,
        })?;
        let level = crate::security_level::SecurityLevel::from_env().map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::security_level::ENV,
                detail,
            }
        })?;
        crate::presence::PresencePolicy::from_env(&known)
            .map_err(|detail| BootRefusal::Invalid {
                var: crate::presence::ENV,
                detail,
            })?
            .with_reads(reads)
            .with_level(level)
            .required_from_env(&known)
            .map_err(|detail| BootRefusal::Invalid {
                var: crate::presence::REQUIRED_ENV,
                detail,
            })?
    };
    // Who may pause a tenant from inside it (27ar). A word that is not a
    // role refuses the boot by name.
    let pausing = crate::pause::PausePolicy::from_env().map_err(|detail| BootRefusal::Invalid {
        var: crate::pause::PAUSE_ROLES_ENV,
        detail,
    })?;
    // What a paused tenant answers, per reason. A reason word that is
    // not on the list, or a status outside 4xx and 503, refuses the boot.
    let pausing =
        pausing.with_answers(crate::pause::PauseAnswers::from_env().map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::pause::PAUSE_ANSWERS_ENV,
                detail,
            }
        })?);
    // Who may move their own tenant off a revoked version. A word that
    // is not a role refuses the boot by name.
    let version_moves =
        crate::revoked_moves::MovePolicy::from_env().map_err(|detail| BootRefusal::Invalid {
            var: crate::revoked_moves::ROLES_ENV,
            detail,
        })?;
    // Which deletes a delegated token may call (SH-20, 11-4d). Naming a
    // platform op, or writing a pattern, refuses the boot by name.
    let delegable = {
        let platform: Vec<String> = crate::platform_ops::specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        crate::delegable::DelegablePolicy::from_env(&platform).map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::delegable::ENV,
                detail,
            }
        })?
    };
    // The app developer's profile template (27ah). Naming a platform op,
    // a role that does not exist, or a pattern refuses the boot by name.
    let access_template = {
        let platform: Vec<String> = crate::platform_ops::specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        crate::access_template::AccessTemplate::from_env(&platform).map_err(|detail| {
            BootRefusal::Invalid {
                var: crate::access_template::ENV,
                detail,
            }
        })?
    };
    // Recovery's settings, read before anything is dialled: a quarantine
    // longer than the contest window, or a delay below its floor, refuses
    // the boot by name.
    let recovery =
        crate::recovery::RecoveryPolicy::from_env().map_err(|e| BootRefusal::Invalid {
            var: e.var,
            detail: e.detail,
        })?;
    // The second step's settings, refused by name when unknown or out of
    // range, before anything is dialled.
    let second_factor = crate::second_factors::SecondFactorConfig::from_env().map_err(|e| {
        BootRefusal::Invalid {
            var: e.var,
            detail: e.detail,
        }
    })?;
    Ok(Policies {
        presence,
        pausing,
        version_moves,
        delegable,
        access_template,
        recovery,
        second_factor,
    })
}

/// What [`accounts_from_env`] reads.
struct Accounts {
    deployment_owners: Vec<String>,
    provisioning: crate::self_serve::SelfServeConfig,
    mail: Option<crate::mail::MailChannel>,
    sync: ordo_api::SyncPacing,
}

/// The deployment owners, self-serve provisioning, the mail channel and the
/// sync pacing.
fn accounts_from_env() -> Result<Accounts, BootRefusal> {
    // The deployment owners, named on the server (`plan-provisioning-on-
    // signup.md` §3). Parsed here so a malformed id refuses the boot
    // before the dial, like every other setting.
    // With the identity service the setting is not read at all, so it
    // never refuses a boot; the boot log names it (step 8).
    let deployment_owners =
        crate::provision::deployment_owners_from(&|k: &str| std::env::var(k).ok()).map_err(
            |detail| BootRefusal::Invalid {
                var: crate::provision::DEPLOYMENT_OWNERS_ENV,
                detail,
            },
        )?;
    let provisioning = crate::self_serve::SelfServeConfig::from_env()
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    // The mail channel (`plan-auth-federated.md` §7.6). Off unless
    // `ORDO_MAIL_KIND` is set; a setting that is set and wrong refuses
    // the boot, naming the setting and never a secret.
    install_limits(&|k: &str| std::env::var(k).ok())?;
    let mail = crate::mail::MailChannel::from_env()
        .map_err(|(var, detail)| BootRefusal::Invalid { var, detail })?;
    let sync = sync_pacing_from(&|k: &str| std::env::var(k).ok())?;
    Ok(Accounts {
        deployment_owners,
        provisioning,
        mail,
        sync,
    })
}

#[cfg(test)]
mod refine_limits {
    use super::*;

    /// The boot refuses a refinement limit of 0 or a non-number, naming
    /// the variable and its default (`refinement-default` ask 6, R8).
    #[test]
    fn a_zero_or_non_number_limit_refuses_the_boot_naming_the_default() {
        let var = "ORDO_REFINE_MAX_IN_VALUES";
        assert_eq!(refine_limit(var, None, 200).unwrap(), 200);
        assert_eq!(refine_limit(var, Some(" 500 "), 200).unwrap(), 500);
        for raw in ["0", "many", "-1", "", "1.5"] {
            let e = refine_limit(var, Some(raw), 200)
                .expect_err(raw)
                .to_string();
            assert!(e.starts_with(var), "{e}");
            assert!(e.contains("the default, 200"), "{e}");
        }
        let e = refine_limit(var, Some("0"), 200).unwrap_err().to_string();
        assert!(e.contains("no off switch"), "{e}");
    }
}

#[cfg(test)]
mod sync_pacing_settings {
    use super::*;

    #[test]
    fn unset_is_the_default_and_each_setting_is_parsed() {
        let none = |_: &str| None;
        let p = sync_pacing_from(&none).unwrap();
        assert_eq!(p, ordo_api::SyncPacing::default());
        assert_eq!((p.page_rows, p.page_wait), (50, Duration::from_millis(50)));
        let env = |k: &str| match k {
            "ORDO_SYNC_PAGE_ROWS" => Some(" 200 ".to_string()),
            "ORDO_SYNC_PAGE_WAIT_MS" => Some("0".to_string()),
            _ => None,
        };
        let p = sync_pacing_from(&env).unwrap();
        assert_eq!((p.page_rows, p.page_wait), (200, Duration::ZERO));
        let env = |k: &str| match k {
            "ORDO_SYNC_PAGE_ROWS" => Some("1000".to_string()),
            "ORDO_SYNC_PAGE_WAIT_MS" => Some("10000".to_string()),
            _ => None,
        };
        let p = sync_pacing_from(&env).unwrap();
        assert_eq!((p.page_rows, p.page_wait), (1000, Duration::from_secs(10)));
    }

    #[test]
    fn a_bad_page_rows_refuses_the_boot_naming_it() {
        for raw in ["0", "1001", "x", "-1", "1.5"] {
            let env = move |k: &str| (k == "ORDO_SYNC_PAGE_ROWS").then(|| raw.to_string());
            let e = sync_pacing_from(&env).expect_err(raw).to_string();
            assert!(e.contains("ORDO_SYNC_PAGE_ROWS"), "{e}");
            assert!(e.contains("from 1 to 1000"), "{e}");
            assert!(e.contains("the default, 50"), "{e}");
        }
    }

    #[test]
    fn a_bad_page_wait_refuses_the_boot_naming_it() {
        for raw in ["10001", "x", "-1", "0.5"] {
            let env = move |k: &str| (k == "ORDO_SYNC_PAGE_WAIT_MS").then(|| raw.to_string());
            let e = sync_pacing_from(&env).expect_err(raw).to_string();
            assert!(e.contains("ORDO_SYNC_PAGE_WAIT_MS"), "{e}");
            assert!(e.contains("from 0 to 10000"), "{e}");
            assert!(e.contains("the default, 50"), "{e}");
        }
    }
}

#[cfg(test)]
mod fixed_values_as_settings {
    use super::*;

    #[test]
    fn a_bad_value_refuses_the_boot_naming_the_setting_and_the_default() {
        let none = |_: &str| None;
        assert_eq!(
            bounded_setting(&none, "ORDO_AUTH_PROVIDER_HANDOFF_SECS", 60, 10, 600).unwrap(),
            60
        );
        for raw in ["0", "9", "601", "x", "-1", "1.5"] {
            let env = move |_: &str| Some(raw.to_string());
            let e = bounded_setting(&env, "ORDO_AUTH_PROVIDER_HANDOFF_SECS", 60, 10, 600)
                .expect_err(raw)
                .to_string();
            assert!(e.contains("ORDO_AUTH_PROVIDER_HANDOFF_SECS"), "{e}");
            assert!(e.contains("the default, 60"), "{e}");
        }
        let env = |_: &str| Some(" 90 ".to_string());
        assert_eq!(
            bounded_setting(&env, "ORDO_AUTH_PROVIDER_HANDOFF_SECS", 60, 10, 600).unwrap(),
            90
        );
    }
}

#[cfg(test)]
mod json_limits {
    use super::*;

    /// The boot refuses a json size or depth limit of 0 or a non-number,
    /// naming the variable and its default (28b).
    #[test]
    fn a_zero_or_non_number_json_limit_refuses_the_boot_naming_the_default() {
        let var = "ORDO_JSON_MAX_BYTES";
        assert_eq!(json_limit(var, None, 262144).unwrap(), 262144);
        assert_eq!(json_limit(var, Some("1048576"), 262144).unwrap(), 1048576);
        for raw in ["0", "big", "-1", ""] {
            let e = json_limit(var, Some(raw), 262144)
                .expect_err(raw)
                .to_string();
            assert!(e.starts_with(var), "{e}");
            assert!(e.contains("the default, 262144"), "{e}");
        }
    }
}

#[cfg(test)]
mod provider_roots_tests {
    use super::{provider_roots, BootRefusal};

    const CA_PEM: &[u8] = include_bytes!("../../tests/fixture/ca.pem");

    fn with(value: Option<&str>, file: std::io::Result<Vec<u8>>) -> Result<(), BootRefusal> {
        let file = std::sync::Mutex::new(Some(file));
        provider_roots(
            &|k| {
                (k == "ORDO_AUTH_PROVIDER_CA_FILE")
                    .then(|| value.map(str::to_string))
                    .flatten()
            },
            &|_| file.lock().unwrap().take().expect("read once"),
        )
        .map(|_| ())
    }

    fn refused_by_name(r: Result<(), BootRefusal>) -> String {
        match r {
            Err(BootRefusal::Invalid { var, detail }) => {
                assert_eq!(var, "ORDO_AUTH_PROVIDER_CA_FILE");
                detail
            }
            other => panic!("expected a refusal naming the setting, got {other:?}"),
        }
    }

    #[test]
    fn unset_trusts_the_public_program_and_a_pem_ca_is_added() {
        assert!(with(None, Ok(Vec::new())).is_ok());
        assert!(with(Some("  "), Ok(Vec::new())).is_ok());
        assert!(with(Some("/ca.pem"), Ok(CA_PEM.to_vec())).is_ok());
    }

    #[test]
    fn an_unreadable_or_empty_file_refuses_the_boot_by_name() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(refused_by_name(with(Some("/nope"), Err(missing))).contains("could not be read"));
        assert!(
            refused_by_name(with(Some("/empty"), Ok(b"not a cert".to_vec())))
                .contains("no PEM CERTIFICATE")
        );
    }
}

/// Owner, 2026-12-24: the door's identity key fetch and the step door's
/// limits are settings with a documented floor and cap.
#[cfg(test)]
mod fetch_limit_tests {
    use super::*;

    fn read_one(var: &str, value: &str) -> Result<(), BootRefusal> {
        let (var, value) = (var.to_string(), value.to_string());
        install_limits(&move |k: &str| (k == var).then(|| value.clone()))
    }

    /// One test, because the limits are process-wide.
    fn unset_installs_the_defaults() {
        install_limits(&|_: &str| None).unwrap();
        assert_eq!(crate::identity_keys::refresh_secs(), 600);
        assert_eq!(crate::identity_keys::unknown_kid_gap_secs(), 60);
        assert_eq!(crate::identity_keys::fetch_timeout().as_secs(), 5);
        assert_eq!(crate::identity_keys::max_set_bytes(), 64 * 1024);
        assert_eq!(crate::step_door::max_answer_bytes(), 4 * 1024 * 1024);
        assert_eq!(crate::step_door::read_secs(), 30);
        assert_eq!(crate::step_door::clone_secs(), 300);
    }

    #[test]
    fn each_is_refused_outside_its_range_naming_the_setting() {
        for (var, floor_ok, below, cap_ok, above) in [
            ("ORDO_IDENTITY_REFRESH_SECS", "60", "59", "86400", "86401"),
            (
                "ORDO_IDENTITY_UNKNOWN_KEY_GAP_SECS",
                "10",
                "9",
                "3600",
                "3601",
            ),
            ("ORDO_IDENTITY_FETCH_TIMEOUT_SECS", "1", "0", "60", "61"),
            (
                "ORDO_IDENTITY_KEY_SET_MAX_BYTES",
                "1024",
                "1023",
                "4194304",
                "4194305",
            ),
            (
                "ORDO_PROMOTION_MAX_ANSWER_BYTES",
                "65536",
                "65535",
                "268435456",
                "268435457",
            ),
            ("ORDO_PROMOTION_READ_TIMEOUT_SECS", "1", "0", "3600", "3601"),
            (
                "ORDO_PROMOTION_CLONE_TIMEOUT_SECS",
                "30",
                "29",
                "3600",
                "3601",
            ),
        ] {
            read_one(var, floor_ok).unwrap();
            read_one(var, cap_ok).unwrap();
            for bad in [below, above, "soon", "-1"] {
                match read_one(var, bad) {
                    Err(BootRefusal::Invalid { var: got, detail }) => {
                        assert_eq!(got, var, "{bad}");
                        assert!(detail.contains(" to "), "{detail}");
                    }
                    other => panic!("{var}={bad}: {other:?}"),
                }
            }
        }
        // The defaults put back for the tests that share this process.
        unset_installs_the_defaults();
    }
}
