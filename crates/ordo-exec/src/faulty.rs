//! An op's failure, by its class (`ordo_fault::Faulty`): the pool's when a
//! pool error is underneath it, broken otherwise. And the one map from the
//! pool's typed error to the executor's refusal ([`pool_refusal`]).

use ordo_api::{ErrorCode, ExecError};

use crate::PoolError;

impl ordo_fault::Faulty for crate::ExecFail {
    fn fault_class(&self) -> ordo_fault::FaultClass {
        self.pool_error()
            .map_or(ordo_fault::FaultClass::Broken, crate::PoolError::class)
    }

    fn words(&self) -> ordo_fault::Words {
        self.pool_error()
            .map_or(ordo_fault::Words::Unmarked, crate::PoolError::words)
    }
}

/// The executor's refusal for a database failure, read from the variant
/// (AGENTS.md rule 9). What a caller can do follows from it:
///
/// - busy (a full pool or database) and a moved pin: `server_busy`, send
///   the same request again shortly. Where nothing may be sealed just now it
///   says so, and what the deployment owner does if it goes on;
/// - a wait for other work that did not end in time: `server_busy` too, and
///   it says what it waited for;
/// - a conflict, or a retry budget spent: `serialization_conflict`, send
///   it again;
/// - the request's own data or bound: `arithmetic_error`,
///   `check_violation`, `invalid_param`, `statement_timeout`, fix it;
/// - anything else: `internal`, with the error's words for the log.
///
/// Read from the variant and never from the words. Whose words the message
/// carries goes with it ([`PoolError::words`]).
pub fn pool_refusal(e: &PoolError) -> ExecError {
    if let PoolError::KeysTooOld(_) = e {
        return ExecError::new(ErrorCode::ServerBusy, e.sentence().trim()).with_words(e.words());
    }
    if e.is_busy() || matches!(e, PoolError::PinMoved { .. }) {
        return ExecError::server_busy();
    }
    let code = match e {
        PoolError::Arithmetic(_) => ErrorCode::ArithmeticError,
        PoolError::CheckViolation(_) => ErrorCode::CheckViolation,
        PoolError::Serialization(_) | PoolError::RetryExhausted { .. } => {
            ErrorCode::SerializationConflict
        }
        PoolError::StatementTimeout(_) => ErrorCode::StatementTimeout,
        PoolError::InvalidInput(_) => ErrorCode::InvalidParam,
        PoolError::LockTimeout(_) => ErrorCode::ServerBusy,
        _ => return ExecError::internal(e.to_string()).with_words(e.words()),
    };
    ExecError::new(code, e.sentence().trim()).with_words(e.words())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's own text is marked where the pool's error becomes an
    /// answer, whatever it says; a variant the caller acts on is not.
    #[test]
    fn the_databases_words_are_marked_by_the_variant() {
        use ordo_fault::Words;
        for e in [
            PoolError::db("could not extend file base/16384"),
            PoolError::LockTimeout(crate::DbDetail::caused_by(
                "canceling statement due to lock timeout",
                std::io::Error::other("the driver's"),
            )),
        ] {
            assert_eq!(pool_refusal(&e).words, Words::Database, "{e}");
            assert_eq!(crate::store_fault_in("reading", e).words(), Words::Database);
        }
        // A wait Ordo bounded itself says what it waited for.
        let waited = "another write of this tenant held up the others";
        let got = pool_refusal(&PoolError::LockTimeout(waited.into()));
        assert_eq!((got.words, got.message.as_str()), (Words::Own, waited));
        assert_eq!(PoolError::SpaceSaturated.words(), Words::Own);
        // Nothing may be sealed just now: not the words of a full pool.
        let got = pool_refusal(&PoolError::KeysTooOld("its row is too old".into()));
        assert_eq!(got.message, "its row is too old");
        // An app's `check` over the text `ERROR: ` names it in the constraint.
        let check = "violates check constraint \"logs$chk0$line<>'ERROR: '\"";
        let got = pool_refusal(&PoolError::CheckViolation(check.into()));
        assert_eq!((got.words, got.message.as_str()), (Words::Own, check));
    }

    /// Each variant's answer, which is what clients act on.
    #[test]
    fn a_pool_error_answers_by_its_variant() {
        let cases: Vec<(PoolError, ErrorCode)> = vec![
            (PoolError::Saturated, ErrorCode::ServerBusy),
            (PoolError::SpaceSaturated, ErrorCode::ServerBusy),
            (
                PoolError::KeysTooOld("read them again".into()),
                ErrorCode::ServerBusy,
            ),
            (
                PoolError::PinMoved {
                    space: "s".into(),
                    held: Some(1),
                    fence: 2,
                },
                ErrorCode::ServerBusy,
            ),
            (
                PoolError::Arithmetic("division by zero".into()),
                ErrorCode::ArithmeticError,
            ),
            (
                PoolError::CheckViolation("chk".into()),
                ErrorCode::CheckViolation,
            ),
            (
                PoolError::Serialization("40001".into()),
                ErrorCode::SerializationConflict,
            ),
            (
                PoolError::exhausted(3, Some(PoolError::Serialization("x".into()))),
                ErrorCode::SerializationConflict,
            ),
            (
                PoolError::StatementTimeout("slow".into()),
                ErrorCode::StatementTimeout,
            ),
            (
                PoolError::InvalidInput("bad".into()),
                ErrorCode::InvalidParam,
            ),
            (PoolError::LockTimeout("held".into()), ErrorCode::ServerBusy),
            (PoolError::DialWaitExceeded(5), ErrorCode::Internal),
            (PoolError::db("relation gone"), ErrorCode::Internal),
        ];
        for (e, want) in cases {
            let got = pool_refusal(&e);
            assert_eq!(got.code, want, "{e}");
            if want != ErrorCode::Internal && want != ErrorCode::ServerBusy {
                // The message is the words after the class, as before.
                let text = e.to_string();
                let rest = text.split_once(':').map(|(_, r)| r.trim()).unwrap();
                assert_eq!(got.message, rest, "{e}");
            }
        }
    }
}
