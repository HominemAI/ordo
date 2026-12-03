//! The fake mail relay and mail API, which live in `ordo_mail::testing`
//! since the mail split (`docs/plan-host-split.md`). This shim keeps
//! `mod mail_support;` working in the host's tests; it can go once they name
//! `ordo_mail::testing` themselves.

pub use ordo_mail::testing::*;
