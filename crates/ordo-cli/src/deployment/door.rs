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

/// The door and the deployment's own space, for a command whose `--space`
/// names the tenant it is about. The deployment's space is `--home`, or
/// ORDO_SPACE.
pub(crate) fn tenant_door(flags: &Flags) -> Result<(crate::wire::Host, String), Outcome> {
    let host = door_only(flags)?;
    let home = flags
        .named_value("--home")
        .map(str::to_string)
        .or_else(crate::wire::home_from_env)
        .ok_or_else(|| {
            Outcome::usage(
                "`--space` names the tenant. Name the deployment's own space with \
                 `--home <s>` (or ORDO_SPACE)\n"
                    .into(),
            )
        })?;
    Ok((host, home))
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
