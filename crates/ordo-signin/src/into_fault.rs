//! [`IntoFault`]: any store error as its typed fault, for the errors of
//! the crates below this one. A leaf: it names nothing else in this crate,
//! so a store module may convert its error without naming
//! [`crate::store_failure`], which names the stores back (2026-12-05; the
//! cycle check caught `email_code` doing so).
//!
//! Each of this crate's own store errors converts beside its type
//! (`email_code.rs`, `federation.rs`, `tickets.rs`).

/// Anything a store fails with, as its typed [`ordo_identity::StoreFault`].
///
/// The one conversion every store error goes through on its way to the
/// edge: the class comes from the error's type (`PoolError::class`, a
/// store's own fault, an op's `server_busy` code), never from its words.
/// [`StoreFailure`] and `ordo_api::ExecError` are both built from it.
pub trait IntoFault {
    fn fault(self) -> ordo_identity::StoreFault;
}

impl IntoFault for ordo_identity::StoreFault {
    fn fault(self) -> ordo_identity::StoreFault {
        self
    }
}

/// A sentence with no class of its own: a store that is broken, never busy.
impl IntoFault for String {
    fn fault(self) -> ordo_identity::StoreFault {
        ordo_identity::StoreFault::unavailable(self)
    }
}

impl IntoFault for &str {
    fn fault(self) -> ordo_identity::StoreFault {
        ordo_identity::StoreFault::unavailable(self)
    }
}

/// The pool's class, and its words. The cause is not kept: a statement can
/// carry an identifier ([`pool_fault`] keeps a busy one's).
impl IntoFault for ordo_exec::PoolError {
    fn fault(self) -> ordo_identity::StoreFault {
        ordo_identity::StoreFault::of_class(self.class(), self.to_string()).saying(self.words())
    }
}

/// The mail outbox's failure, by its own class.
impl IntoFault for ordo_mail::MailError {
    fn fault(self) -> ordo_identity::StoreFault {
        let text = self.to_string();
        ordo_identity::StoreFault::of_class(self.class(), text)
    }
}

/// The identity stores' errors carry their fault.
macro_rules! fault_newtype {
    ($($t:ty),* $(,)?) => {
        $(impl IntoFault for $t {
            fn fault(self) -> ordo_identity::StoreFault {
                self.0
            }
        })*
    };
}

fault_newtype!(
    ordo_identity::CredentialStoreError,
    ordo_identity::ceremony::CeremonyStoreError,
    ordo_identity::directory::DirectoryStoreError,
    ordo_identity::session::RevocationStoreError,
);

impl IntoFault for ordo_identity::DirectoryError {
    fn fault(self) -> ordo_identity::StoreFault {
        match self {
            ordo_identity::DirectoryError::StoreUnavailable(s) => s.0,
            other => ordo_identity::StoreFault::unavailable(other.to_string()),
        }
    }
}

impl IntoFault for ordo_identity::SessionError {
    fn fault(self) -> ordo_identity::StoreFault {
        match self {
            ordo_identity::SessionError::StoreUnavailable(s) => s.0,
            other => ordo_identity::StoreFault::unavailable(other.to_string()),
        }
    }
}

impl IntoFault for ordo_identity::passkey::PasskeyStoreError {
    fn fault(self) -> ordo_identity::StoreFault {
        let text = self.to_string();
        match self {
            ordo_identity::passkey::PasskeyStoreError::Unavailable(f) => {
                ordo_identity::StoreFault::of_class(f.class(), text).saying(f.words())
            }
            _ => ordo_identity::StoreFault::unavailable(text),
        }
    }
}

impl IntoFault for ordo_identity::grants::GrantError {
    fn fault(self) -> ordo_identity::StoreFault {
        let text = self.to_string();
        match self {
            ordo_identity::grants::GrantError::Unavailable(f) => {
                ordo_identity::StoreFault::of_class(f.class(), text).saying(f.words())
            }
            _ => ordo_identity::StoreFault::unavailable(text),
        }
    }
}

impl IntoFault for ordo_identity::delegation::DelegationError {
    fn fault(self) -> ordo_identity::StoreFault {
        let text = self.to_string();
        match self {
            ordo_identity::delegation::DelegationError::Unavailable(f) => {
                ordo_identity::StoreFault::of_class(f.class(), text).saying(f.words())
            }
            _ => ordo_identity::StoreFault::unavailable(text),
        }
    }
}

/// The word an outbox enqueue refused for a full pool carries. The door
/// answers it as `server_busy`; any other outbox failure stays
/// `mail-outbox-unavailable`.
pub(crate) const MAIL_OUTBOX_BUSY: &str = "mail-outbox-busy";

/// A ceremony's error as a store fault, for a store path that calls into
/// one: a store that could not be read keeps its typed fault, a mail outbox
/// refused for a full pool is busy, and anything else is broken, with its
/// sentence.
pub fn auth_fault(e: ordo_identity::AuthError) -> ordo_identity::StoreFault {
    match e {
        ordo_identity::AuthError::StoreUnavailable(c) => c.0,
        ordo_identity::AuthError::UpstreamUnavailable(MAIL_OUTBOX_BUSY) => {
            ordo_identity::StoreFault::of_class(ordo_identity::FaultClass::Busy, MAIL_OUTBOX_BUSY)
        }
        other => ordo_identity::StoreFault::unavailable(other.to_string()),
    }
}

/// An op's error as a store fault, by its code: `server_busy` is busy,
/// anything else is broken, with the op's message.
pub fn exec_fault(e: ordo_api::ExecError) -> ordo_identity::StoreFault {
    let class = if e.code == ordo_api::ErrorCode::ServerBusy {
        ordo_identity::FaultClass::Busy
    } else {
        ordo_identity::FaultClass::Broken
    };
    ordo_identity::StoreFault::of_class(class, e.message).saying(e.words)
}

impl IntoFault for ordo_identity::AuthError {
    fn fault(self) -> ordo_identity::StoreFault {
        auth_fault(self)
    }
}

/// An op's error by its code, with its whole text (`code: message`).
impl IntoFault for ordo_api::ExecError {
    fn fault(self) -> ordo_identity::StoreFault {
        let text = self.to_string();
        let f = exec_fault(self);
        ordo_identity::StoreFault::of_class(f.class(), text).saying(f.words())
    }
}
