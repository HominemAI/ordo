//! The three default words: `today`, `now` and `newid` (DL §2).
//!
//! A shape's default is a literal or one of these. A word has no value until
//! a row is created: the write path gives it one, puts it in the `INSERT`
//! and records it in the command, so the log never says "default". It is
//! therefore never a column `DEFAULT`: a `DEFAULT now()` would be the
//! database's clock, and the log would not know what it had given.

use crate::{Expr, ScalarTy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultWord {
    /// The UTC day of the write. A `date`.
    Today,
    /// The time of the write. A `datetime`.
    Now,
    /// A fresh id for each row, minted as row ids are. An `id`.
    NewId,
}

impl DefaultWord {
    pub const ALL: [DefaultWord; 3] = [Self::Today, Self::Now, Self::NewId];

    /// The word `e` is, as the parser leaves it: a bare name.
    pub fn of(e: &Expr) -> Option<Self> {
        let Expr::Path { segments, .. } = e else {
            return None;
        };
        let [only] = segments.as_slice() else {
            return None;
        };
        Self::ALL.into_iter().find(|w| w.as_str() == only.name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Now => "now",
            Self::NewId => "newid",
        }
    }

    /// The one type of field the word fits.
    pub fn fits(self) -> ScalarTy {
        match self {
            Self::Today => ScalarTy::Date,
            Self::Now => ScalarTy::Datetime,
            Self::NewId => ScalarTy::Id,
        }
    }
}
