//! What each background job is for, in the words the console's Health page
//! shows a deployment owner (`docs/plan-host-jobs.md` C9).
//!
//! Kept beside the jobs and not in the page, so a new job brings its words
//! with it: `without_a_run_handler_the_runner_does_not_start` in
//! `tests/supervisor.rs` fails for one that does not. They are put into the health answer, and never into a replica's row.

/// What a job does, and what has stopped while it does not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Words {
    pub does: &'static str,
    pub while_down: &'static str,
}

/// The words for `job`, or `None` for one this Ordo does not know: a newer
/// replica's.
pub fn of(job: &str) -> Option<Words> {
    let (does, while_down) = match job {
        "triggers.drain" => (
            "Reads what changed in each tenant",
            "No routine woken by a change runs. The changes are kept and read later.",
        ),
        "triggers.batch" => (
            "Queues the routines that changes woke",
            "Routines woken by a change do not start. Their changes are kept.",
        ),
        "triggers.clock" => (
            "Queues scheduled routines",
            "No scheduled routine starts, for any tenant.",
        ),
        "triggers.runner" => (
            "Runs the queued routines",
            "This replica runs no routine. Other replicas take the runs.",
        ),
        "triggers.renew" => (
            "Keeps this replica's claim on the routines it runs",
            "Another replica may start a long run again.",
        ),
        "triggers.adopt" => (
            "Takes over runs a stopped replica left",
            "A run left by a stopped replica waits for another to take it.",
        ),
        "functions.runs.sweep" => (
            "Deletes old function runs",
            "Old function runs stay stored.",
        ),
        "tenant.catchup" => (
            "Brings each tenant's database to the program's version",
            "Tenants that are behind stay closed.",
        ),
        "provisioning.reconciler" => (
            "Marks tenant setups that stopped halfway",
            "A tenant setup that stopped halfway is not shown as failed.",
        ),
        "tenants.setup.sweep" => (
            "Starts stalled tenant setups again",
            "A person whose tenant setup stalled cannot use the app.",
        ),
        "tenant.erased" => (
            "Deletes the databases of deleted tenants",
            "A deleted tenant's data stays on disk.",
        ),
        "sessions.refresh" => (
            "Reads which sessions were ended",
            "This replica may still accept sessions that were ended.",
        ),
        "sessions.sweep" => (
            "Deletes old session records",
            "Old session records stay stored.",
        ),
        "access.refresh" => (
            "Reads each tenant's members and roles",
            "This replica may still let removed or suspended members in.",
        ),
        "live-updates.refresh" => (
            "Keeps live updates connected to each tenant",
            "Open pages may not update by themselves.",
        ),
        "tenants.pause.refresh" => (
            "Reads which tenants are paused",
            "This replica may serve a paused tenant, or refuse a resumed one.",
        ),
        "second-step.levels.refresh" => (
            "Reads each tenant's second sign-in step",
            "This replica may ask for an old second sign-in step.",
        ),
        "tenant-origins.refresh" => (
            "Reads which websites each tenant allows",
            "A website a tenant added is refused on this replica.",
        ),
        "secevent.drain" => (
            "Writes security events",
            "Security events wait in memory, and a restart loses them.",
        ),
        "secevent.checkpoint" => (
            "Signs the security records",
            "Records removed from the end would not be noticed.",
        ),
        "secevent.retain" => (
            "Deletes security records past their keeping time",
            "Old security records stay stored.",
        ),
        "commandlog.checkpoint" => (
            "Signs the log of changes",
            "The log of changes cannot be shortened.",
        ),
        "commandlog.attest" => (
            "Publishes proof of the log of changes",
            "New changes have no published proof yet.",
        ),
        "commandlog.prune" => ("Shortens the log of changes", "The log of changes grows."),
        "attest.deliver" => (
            "Sends proofs to the tenants' webhooks",
            "Tenants' webhooks get nothing. The deliveries are kept.",
        ),
        "keys.reseal" => (
            "Moves stored values to the newest key",
            "A retired key stays in use.",
        ),
        "answers.sweep" => (
            "Deletes answers stored for repeated requests",
            "Old stored answers stay stored.",
        ),
        "blob.gc" => (
            "Deletes files nothing uses",
            "Deleted files stay in file storage.",
        ),
        "usage.flush" => (
            "Writes this replica's usage counts",
            "Usage is not written. The counts are kept in memory, and a restart loses them.",
        ),
        "quotas.refresh" => ("Reads the quotas", "This replica applies old quotas."),
        "usage.rollup" => (
            "Adds up usage for each period",
            "Usage for the last period is not added up.",
        ),
        "auth.ceremony.sweep" => (
            "Deletes sign-ins that were not finished",
            "Unfinished sign-ins stay stored. Signing in works.",
        ),
        "auth.recovery.sweep" => (
            "Deletes passkeys an account recovery replaced",
            "Replaced passkeys stay stored.",
        ),
        "accounts.seats" => (
            "Marks deleted accounts in each tenant they were in",
            "Some tenants show a deleted account as one that left.",
        ),
        "accounts.removal" => (
            "Deletes accounts people asked to remove",
            "Accounts people asked to remove stay stored.",
        ),
        "registrations.sweep" => (
            "Deletes sign-ups that were not finished",
            "Unfinished sign-ups stay stored.",
        ),
        "mail.send" => (
            "Sends mail",
            "No mail is sent. Mail that waits is kept and sent later.",
        ),
        _ => return None,
    };
    Some(Words { does, while_down })
}
