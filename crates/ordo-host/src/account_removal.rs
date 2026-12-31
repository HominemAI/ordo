//! A deleted account, marked and kept, and when its personal data is removed
//! (owner ruling 2026-10-06, person-can-leave ask 11).
//!
//! The owner: *"account should be marked deleted but not removed ... and
//! then dev can decide if they get removed automatically, and they'll have
//! the ability to decide how that information is presented always."*
//!
//! # What deleting an account does now
//!
//! `POST /auth/account/delete` ([`crate::auth::account`]) ends every session
//! and **marks** the identity deleted (`$principal.deleted_at`). A marked
//! identity never signs in again: the directory refuses it on sign-in,
//! step-up and recovery (`ordo_identity::DirectoryError::Deleted`). Its
//! links stay, so its sign-in identifiers name it and cannot be used for
//! anyone else. Its data stays. The act is `identity-deleted` on the
//! deployment's stream.
//!
//! The person's `left` seats in every tenant become `deleted`
//! ([`mark_seats`]), each through the write protocol. Their name stays; the
//! app reads the status and decides how the seat is shown. A tenant that
//! cannot be reached then is tried again by [`AccountSeats`].
//!
//! # When the data is removed: the app developer's setting
//!
//! `ORDO_ACCOUNT_REMOVAL`, read by [`Removal::from_env`]:
//!
//! | Value | What happens |
//! |---|---|
//! | `never` (the default) | the data stays |
//! | `now` | removed in the same request |
//! | `<n>d`, or `<n>` | removed by the `accounts.removal` worker once `n` days have passed |
//!
//! Removal is [`crate::identity_removal::remove`], the path built in 27aq
//! R6, recorded as `identity-removed`.
//!
//! # The setting in force decides, at each pass
//!
//! Accounts already deleted follow the current setting (owner ruling
//! 2026-10-06, person-can-leave ask 12). Nothing is scheduled when an account
//! is deleted. The worker reads `$principal.deleted_at` and works out each
//! account's due time from the setting at that pass: `deleted_at + n days`
//! under `<n>d`, every deleted account under `now`, none under `never`. So
//! shortening the days, or changing to `now`, takes hold at the next boot
//! for accounts already waiting, and an account deleted under `never` is
//! removed once the setting becomes `<n>d` and the time has passed. Removal
//! deletes the `$principal` row, so a pass that runs twice finds nothing the
//! second time.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ordo_exec::{sql_lit, store_fault, Pool};
use ordo_fault::StoreFault;
use ordo_secevent::Recorder;

use crate::release_ops::ReleaseOps;
use crate::set_aside::SetAside;
use crate::settings_declared as declared;
use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};

/// The app developer's setting.
pub const REMOVAL_ENV: &str = "ORDO_ACCOUNT_REMOVAL";

const DAY_SECS: u64 = 86_400;

/// Whether, and when, a deleted account's personal data is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Removal {
    /// Kept. The default the owner ruled.
    #[default]
    Never,
    /// Removed in the request that deletes the account.
    Now,
    /// Removed by the worker once this many days have passed.
    AfterDays(u64),
}

impl Removal {
    /// Read [`REMOVAL_ENV`]. A value that is not understood refuses the boot
    /// rather than being read as the default.
    pub fn from_env() -> Result<Removal, String> {
        Removal::parse(std::env::var(REMOVAL_ENV).ok().as_deref())
    }

    /// [`Removal::from_env`] over a given value.
    pub fn parse(value: Option<&str>) -> Result<Removal, String> {
        let Some(v) = value
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
        else {
            return Ok(Removal::Never);
        };
        match v.as_str() {
            "never" => Ok(Removal::Never),
            "now" => Ok(Removal::Now),
            other => match other.strip_suffix('d').unwrap_or(other).parse::<u64>() {
                Ok(n) if n > 0 => Ok(Removal::AfterDays(n)),
                _ => Err(format!(
                    "`{other}` is `never`, `now`, or a number of days above zero such as `30d`"
                )),
            },
        }
    }

    /// The word the answer and the stream carry.
    pub fn word(&self) -> &'static str {
        match self {
            Removal::Never => "never",
            Removal::Now => "now",
            Removal::AfterDays(_) => "after",
        }
    }

    /// When an account deleted at `at` is due for removal, if ever.
    pub fn due(&self, at: u64) -> Option<u64> {
        match self {
            Removal::Never => None,
            Removal::Now => Some(at),
            Removal::AfterDays(n) => Some(at.saturating_add(n.saturating_mul(DAY_SECS))),
        }
    }

    /// The census line.
    pub fn describe(&self) -> String {
        match self {
            Removal::Never => "a deleted account's data is kept (the default)".to_string(),
            Removal::Now => {
                format!("a deleted account's data is removed at once, set by {REMOVAL_ENV}")
            }
            Removal::AfterDays(n) => {
                format!("a deleted account's data is removed after {n} days, set by {REMOVAL_ENV}")
            }
        }
    }
}

/// Remove the data of `principal` now, and record it. Returns the
/// correlation of the `identity-removed` entry.
pub async fn remove_now(
    control: &Pool,
    stream: Option<&Recorder>,
    principal: &str,
    reason: &str,
    at: u64,
) -> Result<String, StoreFault> {
    crate::identity_removal::remove(control, principal).await?;
    Ok(crate::identity_removal::record(
        stream,
        "identity-removed",
        principal,
        reason,
        None,
        principal,
        at,
    ))
}

/// What [`mark_seats`] did.
#[derive(Debug, Default)]
pub struct Seats {
    /// Seats moved from `left` to `deleted`.
    pub marked: usize,
    /// Databases or tenants that could not be read or written. Named so the
    /// answer says where the mark is missing; nothing else depends on it.
    pub unreached: Vec<String>,
}

/// Mark every `left` seat of `principal`, in every tenant, `deleted`.
///
/// A left seat holds `left:<principal>:<seat>` (see
/// `ordo_write::Fixture::release_seat`), so the person's seats are
/// found over every database the deployment serves from, the way the
/// registration sweep reads who is admitted. Each mark is one converge
/// through the write protocol into its tenant's chain
/// (`Fixture::run_seat_deleted_on`). A seat already marked is skipped, so a
/// second pass changes nothing.
pub async fn mark_seats(release: &ReleaseOps, principal: &str) -> Seats {
    let mut out = Seats::default();
    let prefix = format!("left:{principal}:");
    let targets = match release.members.pools.targets().await {
        Ok(t) => t,
        Err(e) => {
            out.unreached
                .push(format!("the databases could not be listed: {e}"));
            return out;
        }
    };
    let mut found: Vec<(String, String)> = Vec::new();
    for t in targets {
        let pool = match t.pool {
            Ok(p) => p,
            Err(_) => {
                out.unreached.push(t.label.clone());
                continue;
            }
        };
        match pool.table_exists("members").await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => {
                out.unreached.push(t.label.clone());
                continue;
            }
        }
        match pool
            .rows(&format!(
                r#"SELECT "$space", "id" FROM "members"
                   WHERE "kind" = 'principal' AND "status" = 'left'
                     AND starts_with("principal", {})
                   ORDER BY "$space", "id""#,
                sql_lit(&prefix)
            ))
            .await
        {
            Ok(rows) => found.extend(
                rows.into_iter()
                    .filter_map(|r| Some((r.first()?.clone()?, r.get(1)?.clone()?))),
            ),
            Err(_) => out.unreached.push(t.label.clone()),
        }
    }
    for (space, seat) in found {
        let mut written = mark_seat(release, &space, &seat).await;
        // The tenant's pin moved under this node: once more under the new one.
        if let Err(Some(e)) = &written {
            if release.spaces.hears_pin_moved(&space, e.pool_error()).await {
                written = mark_seat(release, &space, &seat).await;
            }
        }
        match written {
            Ok(v) if !v.is_null() && v.as_array().is_some_and(|a| !a.is_empty()) => {
                out.marked += 1;
                release.members.note(
                    &space,
                    &seat,
                    "member-deleted",
                    format!("member={seat} reason=account-deleted"),
                );
            }
            Ok(_) => {}
            Err(_) => out.unreached.push(space),
        }
    }
    out
}

/// Mark one seat, under the version its tenant is served now. The error is
/// `None` when the tenant could not be resolved.
async fn mark_seat(
    release: &ReleaseOps,
    space: &str,
    seat: &str,
) -> Result<serde_json::Value, Option<ordo_exec::ExecFail>> {
    let bound = release.spaces.resolve(space).await.map_err(|_| None)?;
    let f = bound.view.fixture.clone();
    let seat = seat.to_string();
    // Tried again when it loses a race with another write of the tenant.
    bound
        .view
        .exec
        .platform_write_served(bound.log.clone(), None, None, move |db, log| {
            f.run_seat_deleted_on(db, log, &seat)
        })
        .await
        .map_err(Some)
}

/// The name in `$schedules` of the seats still to mark for a person. It does
/// not need the `$principal` row, which `ORDO_ACCOUNT_REMOVAL=now` removes in
/// the same request.
const OWED: &str = "account.seats:";

/// [`mark_seats`], owed until every tenant is reached: written down first, so
/// a server that stops part way leaves it to [`AccountSeats`].
pub async fn mark_seats_owed(release: &ReleaseOps, principal: &str, now: u64) -> Seats {
    let control = &release.members.control;
    let name = format!("{OWED}{principal}");
    let due = now + AccountSeats::DEFAULT_SECS;
    let owe = async {
        let tx = control.begin().await?;
        tx.schedule(&name, due as i64).await?;
        tx.commit().await
    };
    let owed: Result<(), ordo_exec::PoolError> = owe.await;
    if let Err(e) = &owed {
        eprintln!(
            "account delete: the seats still to mark could not be written down, so they are \
             tried once: {e}"
        );
    }
    let seats = mark_seats(release, principal).await;
    if owed.is_ok() && seats.unreached.is_empty() {
        settled(control, &name).await;
    }
    seats
}

/// Every seat is marked. A row that cannot be deleted costs 1 pass that finds
/// nothing.
async fn settled(control: &Pool, name: &str) {
    if let Err(e) = control.unschedule(name).await {
        eprintln!("account delete: {name} is done and could not be forgotten: {e}");
    }
}

/// Marks the seats of deleted accounts that the delete request could not
/// reach: a tenant whose database was away, or whose writes failed. A tenant
/// that is still not reached is named on `/health/deep`, under this job.
/// Each account is tried after 1 minute, then 2, 4 and on, up to
/// `ORDO_WORKER_RETRY_MAX_SECS`. After `ORDO_WORKER_QUARANTINE_AFTER` tries it
/// is written down once in the deployment's security events, and health is no
/// longer `degraded` for it. The slow tries go on.
/// **One replica**, for the reason [`AccountRemovalSweep`] gives.
pub struct AccountSeats {
    release: Arc<ReleaseOps>,
    stream: Arc<Recorder>,
    every: Duration,
    /// By the name each is owed under. How often it was tried is in its
    /// `$schedules` row, so a change of leader does not begin again.
    waiting: Mutex<BTreeMap<String, Waits>>,
    aside: Arc<SetAside>,
}

/// What an account still waits for.
struct Waits {
    tenants: Vec<String>,
    next_at: u64,
    given_up: bool,
}

impl AccountSeats {
    pub const NAME: &'static str = "accounts.seats";
    pub const DEFAULT_SECS: u64 = 60;

    pub fn new(release: Arc<ReleaseOps>, stream: Arc<Recorder>) -> AccountSeats {
        let every = Duration::from_secs(AccountSeats::DEFAULT_SECS);
        AccountSeats {
            release,
            stream,
            every,
            waiting: Mutex::default(),
            aside: Arc::new(SetAside::each_pass(AccountSeats::NAME, every)),
        }
    }

    fn waiting(&self) -> MutexGuard<'_, BTreeMap<String, Waits>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The wait after try number `tries`.
    fn wait(&self, tries: u64) -> u64 {
        // 0 there stops a job for good, and this one's work is owed.
        let longest = match declared::WORKER_RETRY_MAX.checked() {
            0 => declared::WORKER_RETRY_MAX.default(),
            longest => longest,
        };
        let every = self.every.as_secs();
        let tries = i32::try_from(tries.saturating_sub(1)).unwrap_or(i32::MAX);
        every
            .saturating_mul(ordo_exec::triggers::backoff_secs(tries, longest))
            .min(longest.max(every))
    }

    /// One pass over the accounts that are due at `now`. Answers how many
    /// seats it marked.
    pub async fn pass(&self, now: u64) -> Result<u64, ordo_exec::PoolError> {
        let control = &self.release.members.control;
        let due = control.due_under(OWED, now as i64, SWEEP_BATCH).await?;
        let limit = declared::WORKER_QUARANTINE_AFTER.checked();
        let mut marked = 0;
        for (name, tried) in due {
            let principal = name.trim_start_matches(OWED);
            let seats = mark_seats(&self.release, principal).await;
            marked += seats.marked as u64;
            if seats.unreached.is_empty() {
                settled(control, &name).await;
                self.waiting().remove(&name);
                continue;
            }
            let tries = tried + 1;
            let next_at = now + self.wait(tries);
            let tx = control.begin().await?;
            tx.advance_schedule(&name, next_at as i64, true).await?;
            tx.commit().await?;
            if tries == limit {
                let action = format!(
                    "deleted-account-seats-not-marked account={principal} tries={tries} \
                     tenants={}",
                    seats.unreached.join(",")
                );
                eprintln!(
                    "worker {}: {action}. It is tried slowly from here",
                    Self::NAME
                );
                crate::worker::record_act(&self.stream, Self::NAME, action, now);
            }
            for tenant in &seats.unreached {
                let why = "the seat of a deleted account could not be marked".to_string();
                self.aside.unreached(tenant, why, now);
            }
            let waits = Waits {
                tenants: seats.unreached,
                next_at,
                given_up: tries >= limit,
            };
            self.waiting().insert(name, waits);
        }
        // Another replica that led meanwhile may have finished some.
        if !self.waiting().is_empty() {
            let owed = control.due_under(OWED, i64::MAX, i64::MAX).await?;
            self.waiting()
                .retain(|name, _| owed.iter().any(|(o, _)| o == name));
        }
        self.show();
        Ok(marked)
    }

    /// Name each tenant that some account waits for: given up on when every
    /// one of them is, and tried next when the first is.
    fn show(&self) {
        let waiting = self.waiting();
        let mut tenants: BTreeMap<&str, (u64, bool)> = BTreeMap::new();
        for w in waiting.values() {
            for t in &w.tenants {
                let (next_at, given_up) = tenants.entry(t).or_insert((w.next_at, true));
                *next_at = w.next_at.min(*next_at);
                *given_up &= w.given_up;
            }
        }
        self.aside.keep(tenants.keys().copied());
        for (tenant, (next_at, given_up)) in tenants {
            self.aside.paced(tenant, next_at, given_up);
        }
    }
}

impl Worker for AccountSeats {
    fn name(&self) -> &'static str {
        AccountSeats::NAME
    }
    fn set_aside(&self) -> Option<Arc<SetAside>> {
        Some(self.aside.clone())
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move { Ok(Progress::did(self.pass(ctx.now()).await?)) })
    }
}

/// What one removal pass did.
#[derive(Debug, Default)]
pub struct Report {
    pub removed: Vec<String>,
}

/// How many removals one pass makes. The rest are the next pass's, which
/// `Progress::more` asks for at once.
pub const SWEEP_BATCH: i64 = 32;

/// One pass: remove every deleted account that is due under `removal`, the
/// setting in force, oldest deletion first, at most [`SWEEP_BATCH`]. The due
/// time is worked out here from `$principal.deleted_at`, so a changed
/// setting applies to accounts deleted earlier. `Never` removes no one. A
/// removal that fails ends the pass; the account stays marked and the next
/// pass tries again.
pub async fn sweep(
    control: &Pool,
    stream: Option<&Recorder>,
    removal: Removal,
    now: u64,
) -> Result<Report, StoreFault> {
    let mut report = Report::default();
    let cutoff = match removal {
        Removal::Never => return Ok(report),
        Removal::Now => now,
        Removal::AfterDays(n) => match now.checked_sub(n.saturating_mul(DAY_SECS)) {
            Some(c) => c,
            None => return Ok(report),
        },
    };
    if !control
        .table_exists("$principal")
        .await
        .map_err(store_fault)?
    {
        return Ok(report);
    }
    let rows = control
        .rows(&format!(
            r#"SELECT "id" FROM "$principal"
               WHERE "deleted_at" > 0 AND "deleted_at" <= {cutoff}
               ORDER BY "deleted_at", "id" LIMIT {SWEEP_BATCH}"#
        ))
        .await
        .map_err(store_fault)?;
    for p in rows
        .into_iter()
        .filter_map(|r| r.first().cloned().flatten())
    {
        remove_now(control, stream, &p, "deleted-account-due", now).await?;
        report.removed.push(p);
    }
    Ok(report)
}

/// The supervised worker for `ORDO_ACCOUNT_REMOVAL=<n>d` and `now` (under
/// `now` its first pass at boot removes everyone still waiting; the delete
/// route removes at once). Under `never` it is not started. **One replica**,
/// for the registration sweep's reason: two would each remove the same
/// rows, which is idempotent and wasted.
pub struct AccountRemovalSweep {
    pub stream: Arc<Recorder>,
    pub every: Duration,
    /// The setting in force at boot.
    pub removal: Removal,
}

impl AccountRemovalSweep {
    pub const NAME: &'static str = "accounts.removal";
    pub const DEFAULT_SECS: u64 = 600;
}

impl Worker for AccountRemovalSweep {
    fn name(&self) -> &'static str {
        AccountRemovalSweep::NAME
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.every)
    }
    fn requires_leadership(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let report = sweep(&ctx.pool, Some(&self.stream), self.removal, ctx.now())
                .await
                .map_err(WorkerError::from)?;
            let n = report.removed.len();
            Ok(Progress {
                units: n as u64,
                more: n as i64 == SWEEP_BATCH,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_removal_setting_reads_never_now_and_days() {
        assert_eq!(Removal::parse(None), Ok(Removal::Never));
        assert_eq!(Removal::parse(Some(" ")), Ok(Removal::Never));
        assert_eq!(Removal::parse(Some("never")), Ok(Removal::Never));
        assert_eq!(Removal::parse(Some("NOW")), Ok(Removal::Now));
        assert_eq!(Removal::parse(Some("30d")), Ok(Removal::AfterDays(30)));
        assert_eq!(Removal::parse(Some("7")), Ok(Removal::AfterDays(7)));
        assert!(Removal::parse(Some("0d")).is_err());
        assert!(Removal::parse(Some("soon")).is_err());
        assert_eq!(Removal::AfterDays(2).due(100), Some(100 + 2 * DAY_SECS));
        assert_eq!(Removal::Never.due(100), None);
    }
}
