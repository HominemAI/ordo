//! A routine's notice: the outbox kind it is queued under and the composer
//! that writes it at send time. A leaf: the mail wiring registers it without
//! naming the routines.

/// The outbox kind a routine's notice is queued under.
pub const NOTICE_KIND: &str = "routine.notice";

/// The line under every notice. The subject is the program's text. Nothing
/// from a row is in the mail, so the detail stays in the app.
pub const NOTICE_FOOTER: &str = "Open the app to see it.";

/// Writes a routine's notice at send time. The subject is the `notify`
/// text, which the payload carries.
pub struct RoutineNotice;

impl ordo_mail::Composer for RoutineNotice {
    fn compose(
        &self,
        job: &ordo_mail::QueuedMail,
        _now: u64,
    ) -> Result<Option<ordo_mail::Message>, ordo_mail::MailError> {
        let text = job.payload.trim();
        ordo_mail::Message::new(
            job.to.clone(),
            text,
            &format!("{text}\n\n{NOTICE_FOOTER}\n"),
        )
        .map(Some)
    }
}
