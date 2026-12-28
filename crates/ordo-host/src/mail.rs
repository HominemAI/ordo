//! The mail channel, as the host wires it.
//!
//! The channel itself is the `ordo-mail` crate (`docs/plan-host-split.md`):
//! the mailers, the outbox, the composers and the send pass. What stays
//! here names the host's own types: [`MailSend`], the `mail.send` worker on
//! the host's supervisor, and [`boot_composers`], the composers a booted
//! deployment registers.
//!
//! `pub use ordo_mail::*` keeps every `crate::mail::X` and
//! `ordo_host::mail::X` path working, so the split moved no call site. New
//! code may name `ordo_mail` directly; the re-export can go once the call
//! sites do (listed in `docs/plan-host-split.md`).

use std::sync::Arc;

pub use ordo_mail::*;

use crate::supervisor::{BoxFut, Cadence, Progress, Worker, WorkerCtx, WorkerError};
use ordo_signin::passkeys::scrub_fault;

/// The `mail.send` worker: [`run_pass`] on the supervisor's tick.
pub struct MailSend {
    pub mailer: Arc<dyn Mailer>,
    pub composers: Arc<Composers>,
    pub policy: SendPolicy,
}

impl Worker for MailSend {
    fn name(&self) -> &'static str {
        WORKER_NAME
    }
    fn cadence(&self) -> Cadence {
        Cadence::Tick(self.policy.every)
    }
    fn run<'a>(&'a self, ctx: &'a WorkerCtx) -> BoxFut<'a, Result<Progress, WorkerError>> {
        Box::pin(async move {
            let pass = run_pass(
                &ctx.pool,
                &self.mailer,
                &self.composers,
                &self.policy,
                &*ctx.metrics,
                ctx.now(),
            )
            .await
            .map_err(|e| scrub_fault(OUTBOX, e))?;
            Ok(Progress {
                units: (pass.sent + pass.skipped + pass.retrying + pass.dropped) as u64,
                more: pass.more,
            })
        })
    }
}

/// The composers a booted deployment registers: the emailed code's, when
/// `email` is a sign-in method (`plan-auth-federated.md` step 5) or a
/// signed-in person can confirm an address ([`crate::contact_email`]). The
/// same provider writes both kinds of code.
pub fn boot_composers(email: Option<Arc<crate::email_code::EmailCodeProvider>>) -> Composers {
    let mut c = Composers::new();
    // A routine's `notify` (`crate::routines`), whatever the ways in.
    c.register(
        crate::routines::NOTICE_KIND,
        Arc::new(crate::routines::RoutineNotice),
    )
    .expect("one composer per kind, and this is the first");
    // A rollout's alert (`rollout.alert_channel` `mail:<address>`).
    c.register(
        crate::rollout_strategies::ALERT_KIND,
        Arc::new(crate::rollout_strategies::RolloutAlert),
    )
    .expect("one composer per kind, and this is the first");
    // The note to an address that is no longer the account's.
    c.register(
        crate::contact_email::CHANGED_KIND,
        Arc::new(crate::contact_email::ChangedNotice),
    )
    .expect("one composer per kind, and this is the first");
    if let Some(p) = email {
        c.register(crate::email_code::MAIL_KIND, p)
            .expect("one composer per kind, and this is the first");
    }
    c
}
