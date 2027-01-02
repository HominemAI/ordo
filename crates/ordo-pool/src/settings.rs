//! The pool's settings, each declared once. `ordo-host` checks them at boot
//! and [`crate::PoolConfig::from_env`] and [`crate::PoolLimits::from_env`]
//! read them. The dial gate's two are in [`crate::dial_gate`].

use ordo_env::{Number, Unit};

use crate::PoolLimits;

/// A server's port. A tool with none set dials the test cluster's.
pub const PORT: Number = Number::new("ORDO_PG_PORT", Unit::Count, 5432)
    .at_least(1)
    .at_most(65_535);
pub const POOL_SIZE: Number = Number::optional(
    "ORDO_PG_POOL_SIZE",
    Unit::Count,
    "the default, one for each core, from 2 to 8",
)
.at_least(1)
.hint("A pool of 0 connections serves nothing");
/// How long a refused connection waits for the database password to be read
/// again ([`crate::Password`]). Floor 100 ms: a file on a mount takes a
/// moment. Cap 30 seconds: every connection refused meanwhile waits too.
pub const PASSWORD_READ: Number =
    Number::new("ORDO_PG_PASSWORD_READ_TIMEOUT_MS", Unit::Millis, 2_000)
        .at_least(100)
        .at_most(30_000);
/// 0 is no bound.
pub const STATEMENT_TIMEOUT: Number =
    Number::new("ORDO_PG_STATEMENT_TIMEOUT_MS", Unit::Millis, 30_000);
/// 0 keeps idle connections.
pub const IDLE: Number = Number::new(
    "ORDO_PG_IDLE_SECS",
    Unit::Secs,
    PoolLimits::DEFAULT_IDLE.as_secs(),
);
pub const SPACE_RESERVE: Number = Number::optional(
    "ORDO_PG_SPACE_RESERVE",
    Unit::Count,
    "the default, a quarter of the pool and at least 1",
);
pub const WRITE_RETRIES: Number = Number::new(
    crate::WRITE_RETRIES_ENV,
    Unit::Count,
    PoolLimits::DEFAULT_WRITE_RETRIES as u64,
)
.at_most(PoolLimits::MAX_WRITE_RETRIES as u64);
pub const WRITE_RETRY_MAX: Number = Number::new(
    crate::WRITE_RETRY_MAX_ENV,
    Unit::Millis,
    PoolLimits::DEFAULT_WRITE_RETRY_MAX.as_millis() as u64,
)
.at_least(1)
.at_most(PoolLimits::MAX_WRITE_RETRY_MAX_MS);
pub const REGEX_MAX_LEN: Number = Number::new(
    crate::REGEX_MAX_LEN_ENV,
    Unit::Count,
    ordo_plan::REGEX_MAX_LEN_DEFAULT as u64,
)
.at_least(1)
.at_most(crate::REGEX_MAX_LEN_MAX as u64);
pub const WRITE_ALONE_WAIT: Number = Number::new(
    crate::WRITE_ALONE_WAIT_ENV,
    Unit::Millis,
    PoolLimits::DEFAULT_WRITE_ALONE_WAIT.as_millis() as u64,
)
.at_least(*PoolLimits::WRITE_ALONE_WAIT_MS.start())
.at_most(*PoolLimits::WRITE_ALONE_WAIT_MS.end());
pub const WRITE_LOOK_AGAIN: Number = Number::new(
    crate::WRITE_LOOK_AGAIN_ENV,
    Unit::Millis,
    PoolLimits::DEFAULT_WRITE_LOOK_AGAIN.as_millis() as u64,
)
.at_most(PoolLimits::MAX_WRITE_LOOK_AGAIN_MS);
pub const WRITE_ALONE_MAX: Number = Number::new(
    crate::WRITE_ALONE_MAX_ENV,
    Unit::Secs,
    PoolLimits::DEFAULT_WRITE_ALONE_MAX.as_secs(),
)
.at_least(*PoolLimits::WRITE_ALONE_MAX_SECS.start())
.at_most(*PoolLimits::WRITE_ALONE_MAX_SECS.end());
pub const ERASE_WAIT: Number = Number::new(
    crate::ERASE_WAIT_ENV,
    Unit::Secs,
    PoolLimits::DEFAULT_ERASE_WAIT.as_secs(),
)
.at_least(*PoolLimits::ERASE_WAIT_SECS.start())
.at_most(*PoolLimits::ERASE_WAIT_SECS.end());
/// How often a running server reads every tenant's wrapped keys again
/// ([`crate::keystore`]), whatever it was told. Floor 1: it is a query of the
/// whole table. Cap an hour: for as long as this, a replica that missed the
/// notice goes on sealing under the epoch a rotation replaced.
pub const KEYS_REFRESH: Number = Number::new("ORDO_KEYS_REFRESH_SECS", Unit::Secs, 30)
    .at_least(1)
    .at_most(3_600);
/// How old the last whole read of the wrapped keys may be before a server
/// refuses to seal under them ([`crate::keystore`]). At least twice
/// [`KEYS_REFRESH`], checked at boot. Floor 10: below it a slow read stops
/// sealing. Cap a day: until it passes, a server cut off from the keys may
/// seal under one that was replaced, and `ordo keys destroy` waits for it.
pub const KEYS_MAX_AGE: Number = Number::new("ORDO_KEYS_MAX_AGE_SECS", Unit::Secs, 300)
    .at_least(10)
    .at_most(KEYS_MAX_AGE_CAP);
/// The most [`KEYS_MAX_AGE`] can be on any server.
pub const KEYS_MAX_AGE_CAP: u64 = 86_400;
/// How much longer `ordo keys destroy` waits for a silent server than that
/// server may seal ([`crate::nodes::Node::sure_to_have_stopped_after`]), in
/// percent of that time. The server measures it by its own clocks and the
/// command by the database's, so what they may differ by grows with it. Floor
/// 1: a clock that is off by more than 0.05 percent is broken, and 1 is 20
/// times that. Cap 100: twice the time.
pub const KEYS_STOP_SLACK: Number = Number::new("ORDO_KEYS_STOP_SLACK_PERCENT", Unit::Count, 2)
    .at_least(1)
    .at_most(KEYS_STOP_SLACK_CAP);
/// The most [`KEYS_STOP_SLACK`] can be for any command.
pub const KEYS_STOP_SLACK_CAP: u64 = 100;
/// How often the notice connection is checked while nothing arrives, and the
/// first wait before a lost one is opened again
/// ([`crate::jobs::keep_listening`]). Floor 1: each try is a dial. Cap 5
/// minutes: until it is open again, nothing said on it is heard.
pub const LISTEN_CHECK: Number = Number::new("ORDO_LISTEN_CHECK_SECS", Unit::Secs, 5)
    .at_least(1)
    .at_most(300);
/// The longest wait between two tries to open a lost notice connection. The
/// wait starts at [`LISTEN_CHECK`] and doubles, with a random part, so that
/// the servers of one deployment do not all dial a database that just came
/// back. Below [`LISTEN_CHECK`] it counts as that. Floor 1 and cap 5 minutes
/// for the reasons given there.
pub const LISTEN_RETRY_MAX: Number = Number::new("ORDO_LISTEN_RETRY_MAX_SECS", Unit::Secs, 30)
    .at_least(1)
    .at_most(300);
