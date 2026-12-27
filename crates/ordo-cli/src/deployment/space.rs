//! `ordo space`, `import`, `console-key`, `secret` and `fn`: a space's own things.

use super::flags::Flags;
use super::outcome::Outcome;

// ── space ────────────────────────────────────────────────────────────────

/// `ordo space create`, the one subcommand `space` has (17aa piece 3).
///
/// Dispatches on the first positional the way `ordo quota` and `ordo keys`
/// do, for the same reason: room for a second subcommand later (the
/// roadmap's `std.space.reap`) without every existing flag set having to
/// make way for it.
/// `ordo import --bundle <b> --name <n> --host <h> --token <t> --space <s>`.
///
/// Door-only, on `space create`'s precedent and for a reason of its own: an
/// import re-seals every sealed field under the destination's key, and this
/// tool holds no custody. See `crate::wire::import_over_the_wire`.
pub(super) async fn import_cmd(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--bundle", "--name", "--host", "--token", "--space"]) {
        return Outcome::usage(e);
    }
    crate::wire::import_over_the_wire(&flags).await
}

/// `ordo console-key revoke --id <ck-…> --host <h> --token <t> --space <s>`:
/// revoke a console's key from the deployment's side
/// (`std.deployment.revokeConsoleKey`), over the door like `space create`.
pub(super) async fn console_key_cmd(flags: Flags) -> Outcome {
    const USAGE: &str =
        "ordo console-key revoke --id <ck-...> --host <h> --token <t> --space <s>\n";
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(USAGE.into());
    };
    let mut flags = flags;
    flags.positional.remove(0);
    match sub.as_str() {
        "revoke" => {
            if let Err(e) = flags.only(&["--id", "--host", "--token", "--space"]) {
                return Outcome::usage(e);
            }
            crate::wire::revoke_console_key_over_the_wire(&flags).await
        }
        other => Outcome::usage(format!(
            "unknown `ordo console-key` subcommand `{other}`, the only one is `revoke`\n{USAGE}"
        )),
    }
}

/// `ordo secret set|ls|rm`: the deployment's app secrets for backend
/// functions (`plan-backend-functions.md` §5), over the door. A value is read
/// from standard input, never from the command line, and nothing reads one
/// back.
pub(super) async fn secret_cmd(flags: Flags, input: Option<Vec<u8>>) -> Outcome {
    const USAGE: &str =
        "ordo secret set <name> --host <h> --token <t> --space <s>   (value on stdin)\n\
                         ordo secret ls --host <h> --token <t> --space <s>\n\
                         ordo secret rm <name> --host <h> --token <t> --space <s>\n";
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(USAGE.into());
    };
    let mut flags = flags;
    flags.positional.remove(0);
    if flags.named_value("--value").is_some() {
        return Outcome::usage(
            "a secret's value is read from standard input, never from the command line, \
             where it would land in the shell history and the process list:\n  \
             ordo secret set <name> < key.txt\n"
                .into(),
        );
    }
    if let Err(e) = flags.only(&["--host", "--token", "--space"]) {
        return Outcome::usage(format!("{e}\n{USAGE}"));
    }
    let name = |flags: &Flags| match flags.positional.as_slice() {
        [n] => Ok(n.clone()),
        [] => Err(Outcome::usage(format!(
            "`ordo secret {sub}` needs a name\n{USAGE}"
        ))),
        _ => Err(Outcome::usage(format!(
            "`ordo secret {sub}` takes one name; a value is read from standard input\n{USAGE}"
        ))),
    };
    match sub.as_str() {
        "set" => {
            let name = match name(&flags) {
                Ok(n) => n,
                Err(o) => return o,
            };
            let value = match input {
                Some(v) => v,
                None => match read_secret_stdin() {
                    Ok(v) => v,
                    Err(e) => return Outcome::usage(e),
                },
            };
            crate::wire::set_secret_over_the_wire(&flags, &name, value).await
        }
        "ls" => {
            if !flags.positional.is_empty() {
                return Outcome::usage(format!("`ordo secret ls` takes no name\n{USAGE}"));
            }
            crate::wire::list_secrets_over_the_wire(&flags).await
        }
        "rm" => {
            let name = match name(&flags) {
                Ok(n) => n,
                Err(o) => return o,
            };
            crate::wire::remove_secret_over_the_wire(&flags, &name).await
        }
        other => Outcome::usage(format!(
            "unknown `ordo secret` subcommand `{other}`; they are `set`, `ls` and `rm`\n{USAGE}"
        )),
    }
}

/// `ordo fn runs|log`: the deployment's function runs and one run's log
/// (`plan-backend-functions.md` §10), over the door, as the deployment owner.
pub(super) async fn fn_cmd(flags: Flags) -> Outcome {
    const USAGE: &str = "ordo fn runs [<name>] [--limit <n>] --host <h> --token <t> --space <s>\n\
                         ordo fn log <seq> --host <h> --token <t> --space <s>\n";
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(USAGE.into());
    };
    let mut flags = flags;
    flags.positional.remove(0);
    match sub.as_str() {
        "runs" => {
            if let Err(e) = flags.only(&["--host", "--token", "--space", "--limit"]) {
                return Outcome::usage(format!("{e}\n{USAGE}"));
            }
            let limit = match flags.named_value("--limit").map(str::parse::<u64>) {
                None => None,
                Some(Ok(n)) if n >= 1 => Some(n),
                Some(_) => {
                    return Outcome::usage(format!(
                        "`--limit` is a whole number, 1 or more\n{USAGE}"
                    ))
                }
            };
            let name = match flags.positional.as_slice() {
                [] => None,
                [n] => Some(n.clone()),
                _ => {
                    return Outcome::usage(format!(
                        "`ordo fn runs` takes at most one function name\n{USAGE}"
                    ))
                }
            };
            crate::wire::list_fn_runs_over_the_wire(&flags, name.as_deref(), limit).await
        }
        "log" => {
            if let Err(e) = flags.only(&["--host", "--token", "--space"]) {
                return Outcome::usage(format!("{e}\n{USAGE}"));
            }
            let seq = match flags.positional.as_slice() {
                [n] => match n.parse::<u64>() {
                    Ok(s) => s,
                    Err(_) => {
                        return Outcome::usage(format!(
                            "`{n}` is not a run number; `ordo fn runs` lists them\n{USAGE}"
                        ))
                    }
                },
                _ => {
                    return Outcome::usage(format!(
                        "`ordo fn log` takes one run number, as `ordo fn runs` lists it\n{USAGE}"
                    ))
                }
            };
            crate::wire::show_fn_run_over_the_wire(&flags, seq).await
        }
        other => Outcome::usage(format!(
            "unknown `ordo fn` subcommand `{other}`; they are `runs` and `log`\n{USAGE}"
        )),
    }
}

/// The value for `ordo secret set`, from standard input. Refused from a
/// terminal, where typing it would show it on the screen.
fn read_secret_stdin() -> Result<Vec<u8>, String> {
    use std::io::{IsTerminal, Read};
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(
            "`ordo secret set` reads the value from standard input; pipe it in so it \
             is not shown on the screen:\n  ordo secret set <name> < key.txt\n"
                .into(),
        );
    }
    let mut v = Vec::new();
    stdin
        .read_to_end(&mut v)
        .map_err(|e| format!("could not read the value from standard input: {e}\n"))?;
    Ok(v)
}

pub(super) async fn space_cmd(flags: Flags) -> Outcome {
    let Some(sub) = flags.positional.first().cloned() else {
        return Outcome::usage(
            "ordo space create --name <n> --owner <o> --host <h> --token <t> --space <s>\n".into(),
        );
    };
    let mut flags = flags;
    flags.positional.remove(0);
    match sub.as_str() {
        "create" => space_create(flags).await,
        other => Outcome::usage(format!(
            "unknown `ordo space` subcommand `{other}`, the only one is `create`\n"
        )),
    }
}

/// `ordo space create --name <n> --owner <o> --host <h> --token <t> \
/// --space <s>`: mint a tenant through `std.space.create`.
///
/// This command has no database mode. `apply`'s two paths exist because it
/// had a database path before it had a door; `std.space.create` never did,
/// per `tenant_ops.rs`'s module doc, so `--host` is not optional here the
/// way it is for `apply`, and `crate::wire::create_space_over_the_wire`
/// is the whole body: same host resolution, same bearer token, same
/// refusal rendering as `apply --host`, over `ordo_host::tenant_ops::CREATE`
/// instead of `apply_op::APPLY`.
async fn space_create(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--name",
        "--owner",
        "--host",
        "--token",
        "--space",
        // Pins the key `space create` otherwise mints, so a re-run after a
        // lost connection replays the first answer instead of building a
        // second tenant. See `wire::space_create`.
        "--idempotency-key",
    ]) {
        return Outcome::usage(e);
    }
    crate::wire::create_space_over_the_wire(&flags).await
}
