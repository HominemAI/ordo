//! Rate collapse: the open entry is ordinary mutable state, and only its
//! closed summary is ever hashed. An entry closes when no repeat arrived
//! for the quiet gap, or when it has been open for the maximum length.
//!
//! §6.1 gives the rule and the reason together. "Rate-collapsed with a
//! mutable count" is not expressible in an append-only structure — you
//! cannot increment a counter inside an entry that has already been hashed
//! — so nothing is appended while a window is open. The accumulator here is
//! a plain map; at close it becomes a [`StreamEntry`] with the count
//! *inside* the body, and from that moment it is immutable like every other
//! link.
//!
//! # The key is `(scope, about, subject, op)`
//!
//! §6.1 pins `(space, principal, op)`. For `Scope::Space` the space *is*
//! the scope, so `scope` alone carries it and `about` is always `None`;
//! this is the same key the doc names, unchanged. For `Scope::Deployment`
//! every observation shares one `scope`, so the doc's `space` has to come
//! from somewhere else: `about`, the target `Recorder::observe` (§1.2)
//! carried through from the routed observation. Without it (the bug this
//! module carried until `plan-opslog.md` D1b) a principal firing one op at
//! ten thousand spaces degenerated to exactly the `(principal, op)` key the
//! doc rejected: one open window, one closed entry, `count: 10000`,
//! indistinguishable from ten thousand retries against one space. With
//! `about` in the key, the same sweep opens ten thousand windows and closes
//! ten thousand entries, the property the doc's key exists to guarantee,
//! restored for the stream where it was silently missing.
//!
//! **The per-scope window cap ([`Collapser::open_per_scope`]) stays keyed on
//! `Scope` alone, deliberately not on `(Scope, about)`.** If the cap counted
//! per target, a sweep across ten thousand caller-chosen space ids would buy
//! ten thousand independent [`DEFAULT_CAP`]-entry budgets, and the attacker,
//! who chooses the space ids, would be the one sizing the record. Keeping
//! the cap on the scope means one sweep produces at most `DEFAULT_CAP`
//! distinct entries per window plus one [`crate::event::EventKind::Suppressed`]
//! marker, whatever variety of targets it tries: the record degrades before
//! it grows, and the shape of the degradation still says "many distinct
//! targets, and more were suppressed" rather than hiding the sweep behind a
//! budget the sweep itself controls.
//!
//! # What a closed entry carries that the doc's does not
//!
//! The doc says an entry carries the decision. A window keyed on
//! `(scope, subject, op)` can see more than one — `NoMembership` then
//! `PrincipalSuspended` after an operator acts, say — so the closed entry
//! carries the **set** of decisions observed, sorted, deduplicated. Adding
//! the decision to the collapse key instead would have been the other
//! option and is worse: it multiplies entries by a dimension the doc
//! deliberately left out of the key, and it is exactly the dimension an
//! attacker can vary. The set keeps every distinction §6.1 demands while
//! the key stays the one the doc pinned.

use std::collections::{BTreeMap, BTreeSet};

use ordo_commandlog::{CorrelationId, SpaceId, Timestamp};

use crate::event::{EventKind, RecordedDecision, Scope, StreamEntry, Subject, CORRELATION_SAMPLE};

/// The collapse key: `(scope, about, subject, op)`. See the module doc for
/// why `about` has to be a separate field from `scope` and why the
/// per-window cap must not read it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CollapseKey {
    pub scope: Scope,
    /// The target a deployment-scope observation named. `None` for a
    /// space-scope key and for a deployment observation with no target of
    /// its own (a key release names one; the cap's own `Suppressed` marker
    /// does not). Field order matches the doc's `(space, …)`: this sits
    /// right after `scope`, the field it stands in for on the deployment
    /// stream.
    pub about: Option<SpaceId>,
    pub subject: Subject,
    pub op: String,
    /// `Some(reason)` for a window of failed presentations
    /// ([`EventKind::AuthenticationFailed`]), `None` for a window of
    /// denials. The reason is in the key, so two reasons are two entries.
    /// Failures collapse as denials do because many are reachable with no
    /// token at all: uncollapsed, an anonymous flood filled the shared
    /// outbox and pushed out every tenant's evidence (security audit
    /// 2026-11-05, M1).
    pub failed: Option<String>,
    /// `Some((host, reason))` for a window of a function's blocked
    /// outbound calls ([`EventKind::EgressBlocked`]): the op is the
    /// function, `about` the tenant. Host and reason are in the key, so
    /// each pair is its own entry.
    pub blocked: Option<(String, String)>,
}

#[derive(Debug, Clone)]
struct Window {
    decisions: BTreeSet<RecordedDecision>,
    first_at: Timestamp,
    last_at: Timestamp,
    count: u64,
    correlations: Vec<CorrelationId>,
    /// When the window opened, among this collapser's windows: entries
    /// close in the order they opened, not in key order.
    seq: u64,
}

/// The default quiet gap: sixty seconds.
///
/// An entry stays open while repeats keep arriving, and closes when none
/// has arrived for this long (owner, 2026-12-24 and 2026-12-25: repeats
/// become one entry with a count, the first time and the last, and a new
/// entry starts after a quiet gap). Short enough that a burst is legible
/// as a burst when the entry lands, long enough that a determined prober
/// cannot make one entry per request by pacing themselves.
pub const DEFAULT_WINDOW_SECS: u64 = 60;

/// The setting that sets the quiet gap, in seconds (owner, 2026-12-24: a
/// number in the code is a setting, with a documented floor and cap where
/// a value would be unsafe).
pub const WINDOW_SECS_ENV: &str = "ORDO_SECLOG_COLLAPSE_SECS";

/// The shortest gap: 10 s. A shorter one closes an entry per burst
/// second, so a flood of refusals (many need no token) becomes up to
/// [`DEFAULT_CAP`] entries per scope every second and fills the outbox,
/// pushing out other tenants' evidence: the failure the collapse exists to
/// prevent (security audit 2026-11-05, M1). 0 would record every refusal
/// as its own entry.
pub const MIN_WINDOW_SECS: u64 = 10;

/// The longest gap: 1 h. Nothing is hashed while an entry is open, so a
/// longer gap holds refusals in memory, unrecorded, for longer: a restart
/// loses them, and a reader sees a burst an hour late.
pub const MAX_WINDOW_SECS: u64 = 3600;

/// [`WINDOW_SECS_ENV`] from a value: unset or empty is
/// [`DEFAULT_WINDOW_SECS`], [`MIN_WINDOW_SECS`] to [`MAX_WINDOW_SECS`] is
/// that many seconds, anything else is refused with the range.
pub fn window_secs_from(raw: Option<&str>) -> Result<u64, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_WINDOW_SECS);
    };
    match raw.parse::<u64>() {
        Ok(n) if (MIN_WINDOW_SECS..=MAX_WINDOW_SECS).contains(&n) => Ok(n),
        _ => Err(format!(
            "`{raw}` is not a number of seconds from {MIN_WINDOW_SECS} to {MAX_WINDOW_SECS}; \
             unset, an entry closes after {DEFAULT_WINDOW_SECS} s without a repeat"
        )),
    }
}

/// The default longest an entry may stay open: 10 min.
///
/// A steady stream never goes quiet, so without a limit its entry would
/// stay open, unrecorded, for ever. At the limit the entry closes and the
/// next repeat opens a new one.
pub const DEFAULT_MAX_OPEN_SECS: u64 = 600;

/// The setting that sets the longest an entry may stay open, in seconds.
pub const MAX_OPEN_SECS_ENV: &str = "ORDO_SECLOG_COLLAPSE_MAX_SECS";

/// The shortest limit: 60 s. A shorter one closes a steadily repeated
/// event into an entry per minute or faster, the flood the quiet gap's own
/// floor prevents.
pub const MIN_MAX_OPEN_SECS: u64 = 60;

/// The longest limit: 24 h. An open entry is not yet recorded, so a
/// restart loses it and a reader sees a steady stream a day late.
pub const MAX_MAX_OPEN_SECS: u64 = 86_400;

/// [`MAX_OPEN_SECS_ENV`] from a value: unset or empty is
/// [`DEFAULT_MAX_OPEN_SECS`], [`MIN_MAX_OPEN_SECS`] to
/// [`MAX_MAX_OPEN_SECS`] is that many seconds, anything else is refused
/// with the range.
pub fn max_open_secs_from(raw: Option<&str>) -> Result<u64, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_MAX_OPEN_SECS);
    };
    match raw.parse::<u64>() {
        Ok(n) if (MIN_MAX_OPEN_SECS..=MAX_MAX_OPEN_SECS).contains(&n) => Ok(n),
        _ => Err(format!(
            "`{raw}` is not a number of seconds from {MIN_MAX_OPEN_SECS} to {MAX_MAX_OPEN_SECS}; \
             unset, an entry closes after {DEFAULT_MAX_OPEN_SECS} s even if repeats continue"
        )),
    }
}

/// The default per-scope per-window entry cap.
///
/// A cap on distinct `(subject, op)` pairs, not on observations: a single
/// principal hammering one op is one entry however many times they try, and
/// the cap only bites on *variety*, which is the thing that would otherwise
/// grow the record linearly with an attacker's imagination.
pub const DEFAULT_CAP: usize = 256;

/// The accumulator. One per process; the platform drains it from the job
/// queue, off the request path.
#[derive(Debug)]
pub struct Collapser {
    /// The quiet gap: an entry closes when no repeat arrived for this long.
    window_secs: u64,
    /// The longest an entry stays open under a steady stream. Never less
    /// than the gap.
    max_open_secs: u64,
    cap: usize,
    open: BTreeMap<CollapseKey, Window>,
    /// How many windows are open per scope.
    ///
    /// Derivable from [`Collapser::open`] and kept anyway, because deriving
    /// it is what the cap check used to do: a `keys().filter(scope)` scan
    /// on **every observation that opens a new window**, holding the
    /// recorder's mutex, costing O(open windows). That is fastest when
    /// nothing is happening and slowest under a denial storm — the precise
    /// inversion you do not want on a request path. This map makes the cap
    /// check O(log scopes) and the cost flat in the size of the burst.
    open_per_scope: BTreeMap<Scope, usize>,
    /// Per scope: how many observations the cap refused since the last
    /// marker, and when the first of them came.
    suppressed: BTreeMap<Scope, (u64, Timestamp)>,
    /// The next window's [`Window::seq`].
    next_seq: u64,
}

impl Default for Collapser {
    fn default() -> Collapser {
        Collapser::new(DEFAULT_WINDOW_SECS, DEFAULT_CAP)
    }
}

impl Collapser {
    /// A collapser with the default [`DEFAULT_MAX_OPEN_SECS`] limit.
    pub fn new(window_secs: u64, cap: usize) -> Collapser {
        Collapser::with_max_open(window_secs, DEFAULT_MAX_OPEN_SECS, cap)
    }

    /// A collapser with its quiet gap, the longest an entry may stay open
    /// (raised to the gap if lower) and the per-scope entry cap.
    pub fn with_max_open(window_secs: u64, max_open_secs: u64, cap: usize) -> Collapser {
        Collapser {
            window_secs,
            max_open_secs: max_open_secs.max(window_secs),
            cap,
            open: BTreeMap::new(),
            open_per_scope: BTreeMap::new(),
            suppressed: BTreeMap::new(),
            next_seq: 0,
        }
    }

    pub fn window_secs(&self) -> u64 {
        self.window_secs
    }

    pub fn max_open_secs(&self) -> u64 {
        self.max_open_secs
    }

    /// How many windows are open right now. Operational state, not record.
    pub fn open_windows(&self) -> usize {
        self.open.len()
    }

    /// Fold one denial into its window.
    pub fn observe(
        &mut self,
        key: CollapseKey,
        decision: RecordedDecision,
        at: Timestamp,
        correlation: CorrelationId,
    ) {
        self.fold(key, Some(decision), (at, at, 1), correlation);
    }

    /// Fold one failed presentation into its window. `key.failed` names
    /// the reason; the cap and the window are the ones denials share.
    pub fn observe_failure(&mut self, key: CollapseKey, at: Timestamp, correlation: CorrelationId) {
        debug_assert!(key.failed.is_some(), "a failure window names its reason");
        self.fold(key, None, (at, at, 1), correlation);
    }

    /// Fold `count` blocked outbound calls, seen from `first` to `last`,
    /// into their window. A function run already collapsed its own
    /// repeats; this folds runs into one another for as long as the
    /// window is open. `key.blocked` names the host and the reason.
    pub fn observe_blocked(
        &mut self,
        key: CollapseKey,
        first: Timestamp,
        last: Timestamp,
        count: u64,
        correlation: CorrelationId,
    ) {
        debug_assert!(key.blocked.is_some(), "a blocked window names its host");
        self.fold(key, None, (first, last, count.max(1)), correlation);
    }

    fn fold(
        &mut self,
        key: CollapseKey,
        decision: Option<RecordedDecision>,
        (first, at, n): (Timestamp, Timestamp, u64),
        correlation: CorrelationId,
    ) {
        if let Some(w) = self.open.get_mut(&key) {
            w.decisions.extend(decision);
            w.first_at = w.first_at.min(first);
            w.last_at = w.last_at.max(at);
            w.count += n;
            // A bounded sample of distinct correlations: enough to reach the
            // requests behind a burst, never enough to grow with it.
            if w.correlations.len() < CORRELATION_SAMPLE && !w.correlations.contains(&correlation) {
                w.correlations.push(correlation);
            }
            return;
        }
        if self.open_per_scope.get(&key.scope).copied().unwrap_or(0) >= self.cap {
            // The record degrades before it grows.
            self.suppressed.entry(key.scope).or_insert((0, first)).0 += n;
            return;
        }
        *self.open_per_scope.entry(key.scope.clone()).or_insert(0) += 1;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.open.insert(
            key,
            Window {
                decisions: decision.into_iter().collect(),
                first_at: first,
                last_at: at,
                count: n,
                correlations: vec![correlation],
                seq,
            },
        );
    }

    /// Close every entry that has gone quiet (no repeat for the gap) or
    /// has been open for the maximum length, and hand back the entries to
    /// append. Nothing was hashed before this moment.
    pub fn close_due(&mut self, now: Timestamp) -> Vec<StreamEntry> {
        let due: Vec<CollapseKey> = self
            .open
            .iter()
            .filter(|(_, w)| {
                now.0.saturating_sub(w.last_at.0) >= self.window_secs
                    || now.0.saturating_sub(w.first_at.0) >= self.max_open_secs
            })
            .map(|(k, _)| k.clone())
            .collect();
        self.close_keys(due)
    }

    /// Close everything, elapsed or not: shutdown, or a drain the
    /// deployment owner asked for.
    pub fn close_all(&mut self) -> Vec<StreamEntry> {
        let all: Vec<CollapseKey> = self.open.keys().cloned().collect();
        self.close_keys(all)
    }

    fn close_keys(&mut self, keys: Vec<CollapseKey>) -> Vec<StreamEntry> {
        let mut closed: Vec<(CollapseKey, Window)> = keys
            .into_iter()
            .map(|key| {
                let w = self.open.remove(&key).expect("just listed");
                (key, w)
            })
            .collect();
        // Entries close in the order they opened, not in key order.
        closed.sort_by_key(|(_, w)| w.seq);
        let mut scopes: Vec<Scope> = Vec::new();
        let mut out = Vec::new();
        for (key, w) in closed {
            if !scopes.contains(&key.scope) {
                scopes.push(key.scope.clone());
            }
            if let Some(n) = self.open_per_scope.get_mut(&key.scope) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.open_per_scope.remove(&key.scope);
                }
            }
            out.push(StreamEntry {
                scope: key.scope,
                about: key.about,
                subject: key.subject,
                op: key.op,
                kind: match (key.failed, key.blocked) {
                    (Some(reason), _) => EventKind::AuthenticationFailed { reason },
                    (None, Some((host, reason))) => EventKind::EgressBlocked { host, reason },
                    (None, None) => EventKind::Denied(w.decisions),
                },
                first_at: w.first_at,
                last_at: w.last_at,
                count: w.count,
                correlations: w.correlations,
            });
        }
        for scope in scopes {
            if let Some((further, at)) = self.suppressed.remove(&scope) {
                if further > 0 {
                    out.push(StreamEntry {
                        scope,
                        // The marker names no target: it aggregates every
                        // key the cap refused in this scope, which may
                        // span many distinct spaces, so no single `about`
                        // would be honest.
                        about: None,
                        // The marker is about the record, not about anyone:
                        // it is the platform saying it stopped writing, so
                        // it is attributed to the platform.
                        subject: Subject::platform("secevent"),
                        op: String::new(),
                        kind: EventKind::Suppressed { further },
                        first_at: at,
                        last_at: at,
                        count: further,
                        correlations: Vec::new(),
                    });
                }
            }
        }
        out
    }
}
