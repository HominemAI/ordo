//! Spreading the work one event wakes over a short window, so that it is not
//! one burst. A leaf: it names nothing else in this crate.

use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

use ordo_env::{Number, Unit};

/// The shipped window for reading again after a lost listener, in
/// milliseconds.
pub const DEFAULT_SPREAD_MS: u64 = 1_000;
/// `ORDO_LIVE_SPREAD_MS`, declared: the window that work caused by a lost
/// listening connection is spread over. 0 does it at once. The cap is a
/// minute, because an open read shows old data until its turn.
pub const SPREAD: Number =
    Number::new("ORDO_LIVE_SPREAD_MS", Unit::Millis, DEFAULT_SPREAD_MS).at_most(60_000);

/// A random part of `window`, so that everything one event wakes does not
/// act at the same moment.
pub fn part_of(window: Duration) -> Duration {
    let draw = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let millis = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(draw % millis.saturating_add(1))
}
