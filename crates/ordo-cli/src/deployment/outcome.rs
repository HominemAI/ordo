//! What a command produced, and its exit code.

/// What a command produced: text for the deployment owner, and the number the
/// shell gets.
pub struct Outcome {
    pub report: String,
    pub code: i32,
}

impl Outcome {
    pub(crate) fn ok(report: String) -> Outcome {
        Outcome { report, code: 0 }
    }
    pub(crate) fn failed(report: String) -> Outcome {
        Outcome { report, code: 1 }
    }
    pub(crate) fn usage(report: String) -> Outcome {
        Outcome { report, code: 2 }
    }
    /// The command was asked a question and cannot answer it. Not 1, which
    /// a script would read as the answer "no".
    pub(crate) fn cannot_tell(report: String) -> Outcome {
        Outcome { report, code: 5 }
    }
    pub(super) fn tampered(report: String) -> Outcome {
        Outcome { report, code: 3 }
    }
}
