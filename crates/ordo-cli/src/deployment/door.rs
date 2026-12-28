//! The HTTP door, for the commands that have no database path.

use super::flags::Flags;
use super::outcome::Outcome;

/// The door, for a command that has no database path (ruled 2026-11-05:
/// the CLI goes through the door). `direct::gate` has already refused a
/// call with no host; this is the same answer for a caller that skipped it.
pub(crate) fn door_only(flags: &Flags) -> Result<crate::wire::Host, Outcome> {
    match crate::wire::requested(flags) {
        Some(Ok(h)) => Ok(h),
        Some(Err(e)) => Err(Outcome::usage(e)),
        None => Err(Outcome::usage(
            "this command goes through the door: name it with `--host <h>` (or ORDO_HOST), \
             and `--token` or a signed-in session\n"
                .into(),
        )),
    }
}

/// The door for a command that also has a `--direct` path: `None` when
/// `--direct` was typed, whatever `ORDO_HOST` says.
pub(super) fn door_unless_direct(flags: &Flags) -> Option<Result<crate::wire::Host, String>> {
    if flags.direct {
        None
    } else {
        crate::wire::requested(flags)
    }
}

/// The door flags a `versions` subcommand takes besides its own.
pub(crate) const DOOR_FLAGS: [&str; 3] = ["--host", "--token", "--space"];
