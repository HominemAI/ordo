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
