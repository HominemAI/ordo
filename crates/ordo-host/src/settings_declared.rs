//! The number settings, declared: the ones the host owns, and the list of
//! every crate's.
//!
//! [`check`] runs before the boot dials anything, so a value that cannot be
//! used refuses the boot whoever reads it later. `crate::settings` takes a
//! number's range and the value in effect from here, and its tests hold the
//! registry's defaults to these. A setting of another crate is declared
//! beside the code that reads it and listed in [`NUMBERS`].
//!
//! A new number setting is declared as an [`ordo_env::Number`] and added to
//! [`NUMBERS`]. `node scripts/settings-reader.mjs` refuses one read from the
//! environment any other way.

use ordo_egress::tls;
use ordo_env::{BadSetting, Number, Unit};
use ordo_schema::json::JsonLimits;
use ordo_schema::KeyTable;

const DAY: u64 = 86_400;

// ── the server ──
pub const SHUTDOWN_GRACE: Number = Number::new("ORDO_SHUTDOWN_GRACE_SECS", Unit::Secs, 30);
pub const PG_ACQUIRE_TIMEOUT: Number =
    Number::new("ORDO_PG_ACQUIRE_TIMEOUT_MS", Unit::Millis, 2_000);
pub const PG_TENANT_PORT: Number = Number::optional(
    "ORDO_PG_TENANT_PORT",
    Unit::Count,
    "the control database's own port",
)
.at_least(1)
.at_most(65_535);
/// The door's store pool (`runtime::store_pool_config`, which says why 4,
/// 32 and 10 seconds).
pub const PG_STORE_POOL_SIZE: Number = Number::new("ORDO_PG_STORE_POOL_SIZE", Unit::Count, 4)
    .at_least(1)
    .at_most(32);
pub const PG_STORE_ACQUIRE_TIMEOUT: Number =
    Number::new("ORDO_PG_STORE_ACQUIRE_TIMEOUT_MS", Unit::Millis, 10_000)
        .at_least(1)
        .at_most(60_000);
pub const USAGE_FLUSH: Number = Number::new("ORDO_USAGE_FLUSH_SECS", Unit::Secs, 60).at_least(1);
pub const USAGE_ROLLUP: Number =
    Number::new("ORDO_USAGE_ROLLUP_SECS", Unit::Secs, 3_600).at_least(1);
/// How long a row of `$usage_gaps` is kept after it was last written.
pub const USAGE_GAPS_RETENTION: Number =
    Number::new("ORDO_USAGE_GAPS_RETENTION_DAYS", Unit::Days, 400)
        .at_least(31)
        .at_most(3_650);

pub const SESSION: Number = Number::new(
    "ORDO_SESSION_SECS",
    Unit::Secs,
    ordo_identity::session::DEFAULT_SESSION_SECS,
)
.at_least(1)
.hint("A token that expires at the instant it is minted authenticates nobody");
pub const SESSION_MAX: Number = Number::new(
    "ORDO_SESSION_MAX_SECS",
    Unit::Secs,
    ordo_identity::session::DEFAULT_SESSION_MAX_SECS,
);

pub const HANDOFF: Number = Number::new("ORDO_AUTH_HANDOFF_SECS", Unit::Secs, 60)
    .at_least(1)
    .at_most(300);
pub const METHODS_MAX_AGE: Number =
    Number::new("ORDO_AUTH_METHODS_MAX_AGE", Unit::Secs, 60).at_most(3_600);
pub const TENANT_LOCK_WAIT: Number = Number::new(
    ordo_signin::tenant_providers::LOCK_WAIT_ENV,
    Unit::Millis,
    ordo_signin::tenant_providers::DEFAULT_LOCK_WAIT_MS,
)
.at_least(ordo_signin::tenant_providers::MIN_LOCK_WAIT_MS)
.at_most(ordo_signin::tenant_providers::MAX_LOCK_WAIT_MS);
pub const PASSWORD_PENDING_MAX: Number = Number::new(
    ordo_identity::provider::PASSWORD_PENDING_MAX_ENV,
    Unit::Count,
    ordo_identity::provider::PASSWORD_PENDING_MAX as u64,
)
.at_least(10)
.at_most(1_000_000);
pub const DECRYPT_SEEN: Number = Number::new(
    ordo_metrics::decrypt_seen::FLUSH_SETTING,
    Unit::Secs,
    ordo_metrics::decrypt_seen::DEFAULT_FLUSH_SECS,
)
.at_least(1);
pub const NODE_BEAT: Number = Number::new(
    ordo_metrics::node_status::BEAT_SETTING,
    Unit::Secs,
    ordo_metrics::node_status::DEFAULT_BEAT_SECS,
)
.at_least(1);

// ── the workers ──
/// The most: a chunk is 1 transaction, and holds its rows until it commits.
pub const RESEAL_CHUNK: Number = Number::new("ORDO_RESEAL_CHUNK", Unit::Count, 256)
    .at_least(1)
    .at_most(10_000);
/// The most is 1 hour: past it a pass looks stuck.
pub const RESEAL_PAUSE: Number =
    Number::new("ORDO_RESEAL_PAUSE_MS", Unit::Millis, 250).at_most(3_600_000);
/// After each database that is looked at for an earlier signing key, before
/// the next one in its place. The most is 5 s: past it 100,000 databases take
/// most of a day.
pub const KEY_CHANGE_PAUSE: Number =
    Number::new("ORDO_CHECKPOINT_KEY_CHANGE_PAUSE_MS", Unit::Millis, 25).at_most(5_000);
/// How many databases are looked at together. The default and the most are
/// those of the tenant dials, which hold it too.
pub const KEY_CHANGE_AT_ONCE: Number =
    Number::new("ORDO_CHECKPOINT_KEY_CHANGE_AT_ONCE", Unit::Count, 8)
        .at_least(1)
        .at_most(64);
/// How long one round over the databases goes on before its worker does its
/// other work. The least is 5 s, the most 10 minutes: a checkpoint that is due
/// waits for it.
pub const KEY_CHANGE_ROUND: Number =
    Number::new("ORDO_CHECKPOINT_KEY_CHANGE_ROUND_SECS", Unit::Secs, 30)
        .at_least(5)
        .at_most(600);
/// After this, a database a killed server was looking at is free for another.
/// The least is 2 minutes: below the time 1 look may take, two servers look at
/// one database. The most is a day.
pub const KEY_CHANGE_TAKEN: Number =
    Number::new("ORDO_CHECKPOINT_KEY_CHANGE_TAKEN_SECS", Unit::Secs, 900)
        .at_least(120)
        .at_most(DAY);
/// Within this, a database that needed nothing is looked at again. The least
/// is an hour, the most 30 days.
pub const KEY_CHANGE_AGAIN: Number =
    Number::new("ORDO_CHECKPOINT_KEY_CHANGE_AGAIN_SECS", Unit::Secs, DAY)
        .at_least(3_600)
        .at_most(30 * DAY);
/// How often a log still on an earlier signing key is tried again. The most
/// is a day.
pub const KEY_CHANGE: Number = Number::new("ORDO_CHECKPOINT_KEY_CHANGE_SECS", Unit::Secs, 3_600)
    .at_least(60)
    .at_most(DAY);
/// How long `std.deployment.checkpointKeys` may take with `$fresh`, which
/// reads 1 tenant's database while a person waits.
pub const CHECKPOINT_KEYS: Number = Number::new("ORDO_CHECKPOINT_KEYS_SECS", Unit::Secs, 30)
    .at_least(1)
    .at_most(3_600);
/// How often the answers past `ORDO_IDEMPOTENCY_WINDOW_SECS` are deleted. The
/// least is a minute, because a pass visits every tenant's database. The most
/// is a day, because an answer no key opens keeps its epoch until then.
pub const IDEMPOTENCY_SWEEP: Number = Number::new("ORDO_IDEMPOTENCY_SWEEP_SECS", Unit::Secs, 3_600)
    .at_least(60)
    .at_most(DAY);
/// About how many answers of one database a pass drops. The least is a
/// statement's worth. The most is 10 million: past it one tenant's pass takes
/// the time of all the others.
pub const IDEMPOTENCY_SWEEP_ROWS: Number =
    Number::new("ORDO_IDEMPOTENCY_SWEEP_ROWS", Unit::Count, 100_000)
        .at_least(1_000)
        .at_most(10_000_000);
pub const BLOB_GC: Number = Number::new("ORDO_BLOB_GC_SECS", Unit::Secs, 3_600).at_least(1);
pub const BOOTSTRAP_TIMEOUT: Number =
    Number::new("ORDO_BOOTSTRAP_TIMEOUT_SECS", Unit::Secs, 900).at_least(1);
pub const ACCESS_REFRESH: Number = Number::new("ORDO_ACCESS_REFRESH_SECS", Unit::Secs, 30)
    .at_least(1)
    .at_most(DAY);
pub const SESSION_REFRESH: Number =
    Number::new("ORDO_SESSION_REFRESH_SECS", Unit::Secs, 15).at_least(1);
pub const TRIGGERS_IDLE_MAX: Number =
    Number::new("ORDO_TRIGGERS_IDLE_MAX_SECS", Unit::Secs, 10).at_least(1);
pub const TENANT_CATCHUP: Number =
    Number::new("ORDO_TENANT_CATCHUP_SECS", Unit::Secs, 15).at_least(1);
pub const ERASED_FINISH: Number = Number::new("ORDO_ERASED_FINISH_SECS", Unit::Secs, 60)
    .at_least(1)
    .at_most(DAY);
pub const ROUTINE_EACH_MAX_ROWS: Number = Number::new(
    "ORDO_ROUTINE_EACH_MAX_ROWS",
    Unit::Count,
    ordo_plan::each::DEFAULT_EACH_MAX_ROWS as u64,
)
.at_least(1);
pub const FN_RUN_RETENTION: Number = Number::new("ORDO_FN_RUN_RETENTION_DAYS", Unit::Days, 14)
    .at_least(1)
    .at_most(3_650);

// ── routine runs (docs/settings.md says why each range) ──
/// Unset, 1800 or the longest a function may run plus 61, the greater.
pub const TRIGGERS_ADOPT_GRACE: Number = Number::optional(
    "ORDO_TRIGGERS_ADOPT_GRACE_SECS",
    Unit::Secs,
    "the default, 1800 or ORDO_FN_WALL_CEILING_SECS plus 61 if that is more",
)
.at_least(60)
.at_most(90_000);
pub const TRIGGERS_RUN_MAX: Number = Number::optional(
    "ORDO_TRIGGERS_RUN_MAX_SECS",
    Unit::Secs,
    "the default, ORDO_FN_WALL_CEILING_SECS plus 60",
)
.at_least(30)
.at_most(90_000);
pub const PG_QUEUE_POOL_SIZE: Number = Number::new("ORDO_PG_QUEUE_POOL_SIZE", Unit::Count, 2)
    .at_least(1)
    .at_most(32);
pub const TRIGGERS_LEASE: Number = Number::new("ORDO_TRIGGERS_LEASE_SECS", Unit::Secs, 60)
    .at_least(15)
    .at_most(3600);
pub const TRIGGERS_CLAIM_ROWS: Number = Number::new("ORDO_TRIGGERS_CLAIM_ROWS", Unit::Count, 256)
    .at_least(1)
    .at_most(4096);
pub const TRIGGERS_MAX_ATTEMPTS: Number = Number::new(
    "ORDO_TRIGGERS_MAX_ATTEMPTS",
    Unit::Count,
    ordo_exec::triggers::MAX_ATTEMPTS as u64,
)
.at_least(1)
.at_most(20);
pub const TRIGGERS_MAX_ROUNDS: Number = Number::new(
    "ORDO_TRIGGERS_MAX_ROUNDS",
    Unit::Count,
    ordo_exec::triggers::MAX_ROUNDS as u64,
)
.at_least(0)
.at_most(1000);
/// The most dead letters one call replays. Each has a record of its own in
/// the security streams, and all of them are queued in one transaction.
pub const TRIGGERS_REPLAY_ROWS: Number = Number::new("ORDO_TRIGGERS_REPLAY_ROWS", Unit::Count, 100)
    .at_least(1)
    .at_most(1000);
pub const TRIGGERS_BACKOFF_MAX: Number = Number::new(
    "ORDO_TRIGGERS_BACKOFF_MAX_SECS",
    Unit::Secs,
    ordo_exec::triggers::BACKOFF_MAX_SECS,
)
.at_least(1)
.at_most(DAY);
pub const TRIGGERS_BUSY_WAIT: Number = Number::new("ORDO_TRIGGERS_BUSY_WAIT_SECS", Unit::Secs, 1)
    .at_least(1)
    .at_most(300);
pub const TRIGGERS_TURN_WAIT: Number = Number::new("ORDO_TRIGGERS_TURN_WAIT_SECS", Unit::Secs, 10)
    .at_least(1)
    .at_most(300);
pub const WORKER_QUARANTINE_AFTER: Number =
    Number::new("ORDO_WORKER_QUARANTINE_AFTER", Unit::Count, 10)
        .at_least(2)
        .at_most(1000);
/// The longest wait between two tries of a worker past
/// [`WORKER_QUARANTINE_AFTER`]. 0 stops such a worker until the next restart,
/// unless it keeps a list the door answers from.
pub const WORKER_RETRY_MAX: Number = Number::new("ORDO_WORKER_RETRY_MAX_SECS", Unit::Secs, 900)
    .at_least(5)
    .at_most(DAY)
    .or_zero()
    .hint("0 stops a worker that keeps failing until the next restart");
/// How old the list of ended sessions may be (`crate::door_lists`).
pub const SESSIONS_STALE: Number = Number::new("ORDO_SESSIONS_STALE_SECS", Unit::Secs, 300)
    .at_least(1)
    .at_most(DAY);
/// How old the member list may be.
pub const MEMBERS_STALE: Number = Number::new("ORDO_MEMBERS_STALE_SECS", Unit::Secs, 300)
    .at_least(1)
    .at_most(DAY);
/// How old the list of paused tenants may be.
pub const PAUSES_STALE: Number = Number::new("ORDO_PAUSES_STALE_SECS", Unit::Secs, 300)
    .at_least(1)
    .at_most(DAY);
/// How old the tenants' second-step levels may be.
pub const SECOND_STEP_STALE: Number = Number::new("ORDO_SECOND_STEP_STALE_SECS", Unit::Secs, 300)
    .at_least(1)
    .at_most(DAY);
/// The longest wait between two tries of a tenant a worker set aside
/// (`crate::set_aside`).
pub const WORKER_TENANT_RETRY_MAX: Number =
    Number::new("ORDO_WORKER_TENANT_RETRY_MAX_SECS", Unit::Secs, 60)
        .at_least(1)
        .at_most(DAY);
/// How long a leader leaves the lead to the other replicas once a job only
/// the leader runs keeps failing on it (`crate::supervisor`). At least 2
/// leadership ticks, so another replica has asked for it.
pub const LEADER_STEP_DOWN: Number = Number::new("ORDO_LEADER_STEP_DOWN_SECS", Unit::Secs, 60)
    .at_least(10)
    .at_most(3600)
    .or_zero()
    .hint("0 keeps the lead on a replica whose job keeps failing");
/// How long Postgres keeps the lead for a replica whose machine went away
/// without closing its connection. At least 4 leadership ticks: by then a
/// leader that is cut off has seen it and stopped the leader's jobs.
pub const LEADER_LOST: Number = Number::new("ORDO_LEADER_LOST_SECS", Unit::Secs, 30)
    .at_least(20)
    .at_most(3600);
/// How long a job that was quarantined goes without a failure before health
/// calls it well.
/// The least the clock of scheduled routines rests between 2 looks, when a
/// look took longer than its tick.
pub const CLOCK_REST: Number = Number::new("ORDO_TRIGGERS_CLOCK_REST_MS", Unit::Millis, 20)
    .at_least(1)
    .at_most(1_000);
pub const WORKER_SETTLE: Number =
    Number::new("ORDO_WORKER_SETTLE_SECS", Unit::Secs, 300).at_most(DAY);
pub const WORKER_BUSY_RAISE: Number = Number::new("ORDO_WORKER_BUSY_RAISE_SECS", Unit::Secs, 60)
    .at_least(5)
    .at_most(3600);
pub const WORKER_SHUTDOWN_GRACE: Number =
    Number::new("ORDO_WORKER_SHUTDOWN_GRACE_SECS", Unit::Secs, 10)
        .at_least(1)
        .at_most(3600);

// ── sharing ──
pub const SHARE_MAX: Number =
    Number::optional("ORDO_SHARE_MAX_SECS", Unit::Secs, "no ceiling").at_least(1);
pub const SHARE_LINK_DEFAULT: Number = Number::new(
    "ORDO_SHARE_LINK_DEFAULT_SECS",
    Unit::Secs,
    ordo_blob::BlobPolicy::DEFAULT.share_ttl_default.as_secs(),
)
.at_least(1);

// ── the language layer's, which reads no environment of its own ──
pub const JSON_MAX_BYTES: Number = Number::new(
    "ORDO_JSON_MAX_BYTES",
    Unit::Bytes,
    ordo_schema::json::DEFAULT_MAX_BYTES as u64,
)
.at_least(1)
.hint("A limit of 0 refuses every json document");
pub const JSON_MAX_DEPTH: Number = Number::new(
    "ORDO_JSON_MAX_DEPTH",
    Unit::Count,
    ordo_schema::json::DEFAULT_MAX_DEPTH as u64,
)
.at_least(1)
.hint("A limit of 0 refuses every json document");
/// The most elements a list parameter may carry.
pub const LIST_MAX_ELEMENTS: Number = Number::new(
    ordo_schema::list_limit::SETTING,
    Unit::Count,
    ordo_schema::list_limit::DEFAULT_MAX_ELEMENTS as u64,
)
.at_least(1)
.at_most(ordo_syntax::LIST_MAX_ELEMENTS_CAP as u64);
/// The file of extra key abbreviations.
pub const KEY_ABBREVIATIONS_ENV: &str = "ORDO_KEY_ABBREVIATIONS";

// ── fixed values made settings ──
pub const SYNC_PAGE_ROWS: Number = Number::new(
    "ORDO_SYNC_PAGE_ROWS",
    Unit::Count,
    ordo_api::DEFAULT_SYNC_PAGE_ROWS as u64,
)
.at_least(ordo_api::SYNC_PAGE_ROWS_BOUNDS.0 as u64)
.at_most(ordo_api::SYNC_PAGE_ROWS_BOUNDS.1 as u64);
pub const SYNC_PAGE_WAIT: Number = Number::new(
    "ORDO_SYNC_PAGE_WAIT_MS",
    Unit::Millis,
    ordo_api::DEFAULT_SYNC_PAGE_WAIT_MS,
)
.at_least(ordo_api::SYNC_PAGE_WAIT_MS_BOUNDS.0)
.at_most(ordo_api::SYNC_PAGE_WAIT_MS_BOUNDS.1);
pub const PROVIDER_HANDOFF: Number = Number::new(
    "ORDO_AUTH_PROVIDER_HANDOFF_SECS",
    Unit::Secs,
    ordo_identity::HANDOFF_TTL_SECS,
)
.at_least(10)
.at_most(600);
pub const PROVIDER_REQUEST: Number = Number::new(
    "ORDO_AUTH_PROVIDER_REQUEST_SECS",
    Unit::Secs,
    ordo_signin::federation::FETCH_TIMEOUT.as_secs(),
)
.at_least(1)
.at_most(60);
pub const MAIL_SUBJECT_MAX: Number = Number::new(
    "ORDO_MAIL_SUBJECT_MAX_BYTES",
    Unit::Bytes,
    ordo_egress::smtp::SUBJECT_CAP as u64,
)
.at_least(20)
.at_most(998);
pub const MAIL_TEXT_MAX: Number = Number::new(
    "ORDO_MAIL_TEXT_MAX_BYTES",
    Unit::Bytes,
    ordo_egress::smtp::TEXT_CAP as u64,
)
.at_least(1024)
.at_most(1024 * 1024);
pub const IDENTITY_REFRESH: Number = Number::new(
    "ORDO_IDENTITY_REFRESH_SECS",
    Unit::Secs,
    ordo_signin::identity_keys::REFRESH_SECS,
)
.at_least(60)
.at_most(DAY);
pub const IDENTITY_KEY_CHECK: Number = Number::new(
    ordo_signin::identity_keys::CHECK_ENV,
    Unit::Secs,
    ordo_signin::identity_keys::KEY_SET_CHECK_SECS,
)
.at_least(ordo_signin::identity_keys::KEY_SET_CHECK_SECS_MIN)
.at_most(ordo_signin::identity_keys::KEY_SET_CHECK_SECS_MAX);
pub const IDENTITY_UNKNOWN_KEY_GAP: Number = Number::new(
    "ORDO_IDENTITY_UNKNOWN_KEY_GAP_SECS",
    Unit::Secs,
    ordo_signin::identity_keys::UNKNOWN_KID_GAP_SECS,
)
.at_least(10)
.at_most(3_600);
pub const IDENTITY_KEY_RESTORED: Number = Number::new(
    "ORDO_IDENTITY_KEY_RESTORED_SECS",
    Unit::Secs,
    ordo_signin::identity_keys::RESTORED_AFTER_SECS,
)
.at_least(ordo_signin::identity_keys::RESTORED_AFTER_SECS_MIN)
.at_most(ordo_signin::identity_keys::RESTORED_AFTER_SECS_MAX);
pub const IDENTITY_KEY_TRIES: Number = Number::new(
    "ORDO_IDENTITY_KEY_TRIES",
    Unit::Count,
    ordo_signin::identity_keys::TRIES,
)
.at_least(ordo_signin::identity_keys::TRIES_MIN)
.at_most(ordo_signin::identity_keys::TRIES_MAX);
/// Taken identifiers one first-password ticket may be told of before it is
/// spent (owner, 2027-01-02).
pub const PASSWORD_TICKET_TRIES: Number = Number::new(
    "ORDO_PASSWORD_TICKET_TRIES",
    Unit::Count,
    ordo_signin::tickets::PASSWORD_TRIES,
)
.at_least(ordo_signin::tickets::PASSWORD_TRIES_MIN)
.at_most(ordo_signin::tickets::PASSWORD_TRIES_MAX);
/// The same across every ticket of one issuer, in any hour.
pub const PASSWORD_TICKET_ISSUER_TRIES: Number = Number::new(
    "ORDO_PASSWORD_TICKET_ISSUER_TRIES",
    Unit::Count,
    ordo_signin::tickets::ISSUER_TRIES,
)
.at_least(ordo_signin::tickets::ISSUER_TRIES_MIN)
.at_most(ordo_signin::tickets::ISSUER_TRIES_MAX);
pub const IDENTITY_KEY_AGE_WARN: Number = Number::new(
    ordo_signin::identity_keys::AGE_WARN_ENV,
    Unit::Secs,
    ordo_signin::identity_keys::AGE_WARN_SECS,
)
.at_least(ordo_signin::identity_keys::AGE_WARN_SECS_MIN)
.at_most(ordo_signin::identity_keys::AGE_WARN_SECS_MAX);
pub const IDENTITY_FETCH_TIMEOUT: Number = Number::new(
    ordo_signin::identity_keys::FETCH_TIMEOUT_ENV,
    Unit::Secs,
    ordo_signin::identity_keys::FETCH_TIMEOUT.as_secs(),
)
.at_least(1)
.at_most(60);
pub const IDENTITY_KEY_SET_MAX: Number = Number::new(
    ordo_signin::identity_keys::MAX_SET_BYTES_ENV,
    Unit::Bytes,
    ordo_signin::identity_keys::MAX_SET_BYTES as u64,
)
.at_least(1024)
.at_most(4 * 1024 * 1024);
pub const PROMOTION_MAX_ANSWER: Number = Number::new(
    "ORDO_PROMOTION_MAX_ANSWER_BYTES",
    Unit::Bytes,
    ordo_evolution::step_door::MAX_ANSWER_BYTES as u64,
)
.at_least(64 * 1024)
.at_most(256 * 1024 * 1024);
pub const PROMOTION_READ_TIMEOUT: Number = Number::new(
    "ORDO_PROMOTION_READ_TIMEOUT_SECS",
    Unit::Secs,
    ordo_evolution::step_door::READ_SECS,
)
.at_least(1)
.at_most(3_600);
pub const PROMOTION_CLONE_TIMEOUT: Number = Number::new(
    "ORDO_PROMOTION_CLONE_TIMEOUT_SECS",
    Unit::Secs,
    ordo_evolution::step_door::CLONE_SECS,
)
.at_least(30)
.at_most(3_600);

/// Every declared number setting.
pub static NUMBERS: &[Number] = &[
    SHUTDOWN_GRACE,
    PG_ACQUIRE_TIMEOUT,
    PG_TENANT_PORT,
    PG_STORE_POOL_SIZE,
    PG_STORE_ACQUIRE_TIMEOUT,
    SESSION,
    SESSION_MAX,
    HANDOFF,
    METHODS_MAX_AGE,
    TENANT_LOCK_WAIT,
    PASSWORD_PENDING_MAX,
    DECRYPT_SEEN,
    NODE_BEAT,
    USAGE_FLUSH,
    USAGE_ROLLUP,
    USAGE_GAPS_RETENTION,
    RESEAL_CHUNK,
    RESEAL_PAUSE,
    KEY_CHANGE_PAUSE,
    KEY_CHANGE_AT_ONCE,
    KEY_CHANGE_ROUND,
    KEY_CHANGE_TAKEN,
    KEY_CHANGE_AGAIN,
    KEY_CHANGE,
    CHECKPOINT_KEYS,
    ordo_exec::replay_cache::WINDOW,
    ordo_exec::replay_cache::RESERVATION,
    ordo_api::idempotency::KEY_MAX,
    IDEMPOTENCY_SWEEP,
    IDEMPOTENCY_SWEEP_ROWS,
    BLOB_GC,
    BOOTSTRAP_TIMEOUT,
    ACCESS_REFRESH,
    SESSION_REFRESH,
    TRIGGERS_IDLE_MAX,
    TENANT_CATCHUP,
    ERASED_FINISH,
    ROUTINE_EACH_MAX_ROWS,
    FN_RUN_RETENTION,
    ordo_fn::PER_TENANT,
    ordo_fn::PER_REPLICA,
    TRIGGERS_ADOPT_GRACE,
    TRIGGERS_RUN_MAX,
    PG_QUEUE_POOL_SIZE,
    TRIGGERS_LEASE,
    TRIGGERS_CLAIM_ROWS,
    TRIGGERS_MAX_ATTEMPTS,
    TRIGGERS_MAX_ROUNDS,
    TRIGGERS_REPLAY_ROWS,
    TRIGGERS_BACKOFF_MAX,
    TRIGGERS_BUSY_WAIT,
    TRIGGERS_TURN_WAIT,
    WORKER_QUARANTINE_AFTER,
    WORKER_RETRY_MAX,
    WORKER_TENANT_RETRY_MAX,
    LEADER_STEP_DOWN,
    LEADER_LOST,
    WORKER_SETTLE,
    ordo_exec::triggers::CLOCK_LATE,
    CLOCK_REST,
    ordo_exec::skips::SKIPS_RETENTION,
    SESSIONS_STALE,
    MEMBERS_STALE,
    PAUSES_STALE,
    SECOND_STEP_STALE,
    WORKER_BUSY_RAISE,
    WORKER_SHUTDOWN_GRACE,
    SHARE_MAX,
    SHARE_LINK_DEFAULT,
    JSON_MAX_BYTES,
    JSON_MAX_DEPTH,
    LIST_MAX_ELEMENTS,
    SYNC_PAGE_ROWS,
    SYNC_PAGE_WAIT,
    PROVIDER_HANDOFF,
    PROVIDER_REQUEST,
    MAIL_SUBJECT_MAX,
    MAIL_TEXT_MAX,
    IDENTITY_REFRESH,
    IDENTITY_KEY_CHECK,
    IDENTITY_UNKNOWN_KEY_GAP,
    IDENTITY_KEY_RESTORED,
    IDENTITY_KEY_TRIES,
    PASSWORD_TICKET_TRIES,
    PASSWORD_TICKET_ISSUER_TRIES,
    IDENTITY_KEY_AGE_WARN,
    IDENTITY_FETCH_TIMEOUT,
    IDENTITY_KEY_SET_MAX,
    PROMOTION_MAX_ANSWER,
    PROMOTION_READ_TIMEOUT,
    PROMOTION_CLONE_TIMEOUT,
    ordo_exec::settings::PORT,
    ordo_exec::settings::POOL_SIZE,
    ordo_exec::settings::STATEMENT_TIMEOUT,
    ordo_exec::settings::IDLE,
    ordo_exec::settings::SPACE_RESERVE,
    ordo_exec::settings::WRITE_RETRIES,
    ordo_exec::settings::WRITE_RETRY_MAX,
    ordo_exec::settings::WRITE_ALONE_WAIT,
    ordo_exec::settings::WRITE_LOOK_AGAIN,
    ordo_exec::settings::WRITE_ALONE_MAX,
    ordo_exec::settings::ERASE_WAIT,
    ordo_exec::settings::REGEX_MAX_LEN,
    ordo_exec::settings::KEYS_REFRESH,
    ordo_exec::settings::KEYS_MAX_AGE,
    ordo_exec::settings::KEYS_STOP_SLACK,
    ordo_exec::settings::LISTEN_CHECK,
    ordo_exec::settings::LISTEN_RETRY_MAX,
    ordo_exec::settings::PASSWORD_READ,
    ordo_exec::dial_gate::TENANT_DIAL_CONCURRENCY,
    ordo_exec::dial_gate::TENANT_DIAL_WAIT,
    ordo_metrics::observed_cost::MAX_OPS,
    ordo_metrics::observed_cost::MAX_SPACE_ENTRIES,
    ordo_exec::cadence::UNDO_HORIZON,
    ordo_secevent::alert::THRESHOLD,
    ordo_secevent::alert::WINDOW,
    ordo_secevent::DEPLOYMENT_RETENTION_DAYS,
    ordo_api::live::MAX_READS,
    ordo_api::live::IDLE_CLOSE,
    ordo_api::live::RECHECK,
    ordo_api::spread::SPREAD,
    ordo_api::refine::MAX_CONDITIONS,
    ordo_api::refine::MAX_IN_VALUES,
    ordo_api::refine::MAX_LIMIT,
    ordo_api::download::PER_HOUR,
    ordo_api::download::MAX_BYTES,
    ordo_evolution::schema_apply::LOCK_TIMEOUT,
    ordo_evolution::schema_apply::LOCK_TRIES,
    ordo_evolution::schema_apply::LOCK_BACKOFF,
    ordo_evolution::rollouts::TICK,
    ordo_evolution::external_check::WATCH,
    ordo_evolution::versions::PINS_RECONCILE,
    ordo_evolution::tenant_erased::DROP_AFTER,
    ordo_secstream::attestdrain::AT_ONCE,
    ordo_secstream::attestdrain::PER_SPACE,
    ordo_secstream::attestdrain::DATABASE_WAIT,
    ordo_secstream::attestdrain::AWAY_RETRY_MAX,
    ordo_secstream::attestdrain::AWAY_GIVE_UP,
    ordo_signin::registrations::TTL,
    ordo_peer::peer_reads::MAX_ROWS,
    ordo_peer::peer_reads::BATCH_KEYS,
    ordo_peer::grant_keys::DEFAULT_DAYS,
    ordo_peer::grant_keys::MAX_PER_GRANT,
    ordo_peer::grant_keys::OPS_MAX_LINES,
    ordo_peer::grant_keys::OPS_MAX_BYTES,
];

/// The declaration of `name`, when it has one.
pub fn find(name: &str) -> Option<&'static Number> {
    NUMBERS.iter().find(|n| n.name == name)
}

/// Refuse the first setting in `env` whose value cannot be used, by name:
/// every declared number, the key table's file, and the branch idle period
/// (`<n>d`, which is not a number alone).
pub fn check(env: &dyn Fn(&str) -> Option<String>) -> Result<(), BadSetting> {
    for n in NUMBERS {
        n.given(env(n.name).as_deref())?;
    }
    key_table(env).map_err(|detail| BadSetting {
        name: KEY_ABBREVIATIONS_ENV,
        detail,
    })?;
    ordo_exec::tls::check(env)?;
    key_exchange(env(tls::KEY_EXCHANGE_ENV), tls::KeyExchange::parse)?;
    ordo_evolution::branches::idle_from(env(ordo_evolution::branches::IDLE_ENV).as_deref())
        .map(|_| ())
        .map_err(|detail| BadSetting {
            name: ordo_evolution::branches::IDLE_ENV,
            detail,
        })
}

/// The table in the file `ORDO_KEY_ABBREVIATIONS` names; the built-ins
/// alone when it is unset or empty.
fn key_table(env: &dyn Fn(&str) -> Option<String>) -> Result<KeyTable, String> {
    let Some(path) = env(KEY_ABBREVIATIONS_ENV).filter(|p| !p.trim().is_empty()) else {
        return Ok(KeyTable::default());
    };
    let text = std::fs::read_to_string(path.trim())
        .map_err(|e| format!("the file `{path}` cannot be read: {e}"))?;
    KeyTable::parse(&text).map_err(|e| format!("the file `{path}`, {e}"))
}

/// Give the language layer the settings it runs under. A server and
/// `ordo` call it before anything compiles.
pub fn install_language_settings() {
    let env = |k: &str| std::env::var(k).ok();
    KeyTable::install(key_table(&env).map_err(|e| format!("{KEY_ABBREVIATIONS_ENV}: {e}")));
    ordo_schema::json::install_limits(JsonLimits {
        max_bytes: JSON_MAX_BYTES.checked() as usize,
        max_depth: JSON_MAX_DEPTH.checked() as usize,
    });
    ordo_schema::list_limit::install(LIST_MAX_ELEMENTS.checked() as usize);
}

/// Give outgoing TLS the key exchange it offers (`ORDO_TLS_KEY_EXCHANGE`).
/// A server, `ordo` and the playground call it before they dial anything.
pub fn install_tls_settings() -> Result<(), BadSetting> {
    key_exchange(ordo_env::text(tls::KEY_EXCHANGE_ENV), tls::install)
}

fn key_exchange(
    raw: Option<String>,
    read: impl FnOnce(Option<&str>) -> Result<tls::KeyExchange, String>,
) -> Result<(), BadSetting> {
    read(raw.as_deref())
        .map(|_| ())
        .map_err(|detail| BadSetting {
            name: tls::KEY_EXCHANGE_ENV,
            detail,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One bad value of each kind, and each refusal names its setting, the
    /// value given and what it takes.
    #[test]
    fn a_bad_value_of_each_kind_is_refused_by_name() {
        for (name, raw, says) in [
            ("ORDO_BLOB_GC_SECS", "abc", "1 or more"),
            ("ORDO_RESEAL_CHUNK", "0", "from 1 to 10000"),
            ("ORDO_IDEMPOTENCY_WINDOW_SECS", "299", "from 300 to 2592000"),
            ("ORDO_IDEMPOTENCY_SWEEP_SECS", "59", "from 60 to 86400"),
            (
                "ORDO_IDEMPOTENCY_SWEEP_ROWS",
                "999",
                "from 1000 to 10000000",
            ),
            ("ORDO_IDEMPOTENCY_RESERVATION_SECS", "301", "from 15 to 300"),
            ("ORDO_IDEMPOTENCY_KEY_MAX_BYTES", "63", "from 64 to 233962"),
            ("ORDO_RESEAL_PAUSE_MS", "250ms", "of milliseconds"),
            ("ORDO_FN_RUN_RETENTION_DAYS", "3651", "from 1 to 3650"),
            ("ORDO_JSON_MAX_BYTES", "0", "refuses every json document"),
            ("ORDO_LIST_MAX_ELEMENTS", "0", "from 1 to 10000"),
            ("ORDO_LIST_MAX_ELEMENTS", "10001", "from 1 to 10000"),
            ("ORDO_SHARE_MAX_SECS", "0", "no ceiling"),
            ("ORDO_PASSWORD_TICKET_TRIES", "0", "from 1 to 20"),
            ("ORDO_PASSWORD_TICKET_TRIES", "21", "from 1 to 20"),
            ("ORDO_PASSWORD_TICKET_ISSUER_TRIES", "0", "from 1 to 1000"),
            (
                "ORDO_PASSWORD_TICKET_ISSUER_TRIES",
                "1001",
                "from 1 to 1000",
            ),
            ("ORDO_PG_TENANT_PORT", "65536", "from 1 to 65535"),
            ("ORDO_BRANCH_IDLE_LIST_AFTER", "soon", "<n>d"),
            ("ORDO_KEY_ABBREVIATIONS", "/no/such/file", "cannot be read"),
        ] {
            let e = check(&|k| (k == name).then(|| raw.to_string())).unwrap_err();
            assert_eq!(e.name, name);
            assert!(e.detail.contains(raw), "{e}");
            assert!(e.detail.contains(says), "{e}");
        }
        assert_eq!(check(&|_| None), Ok(()));
    }

    #[test]
    fn a_setting_is_declared_once() {
        let mut names: Vec<&str> = NUMBERS.iter().map(|n| n.name).collect();
        names.sort_unstable();
        let all = names.len();
        names.dedup();
        assert_eq!(names.len(), all);
    }
}
