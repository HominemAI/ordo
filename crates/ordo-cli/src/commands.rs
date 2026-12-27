//! The commands `ordo` takes, and the help for each.
//!
//! [`COMMANDS`] is the dispatch table: `main` runs no verb that is not in it.
//! [`USAGE`] is what `ordo --help` prints, and each command's own help is cut
//! out of the same text, so the two cannot differ.

/// The whole help text. An entry is a line that starts `  ordo <command>`
/// with the lines indented further under it.
pub const USAGE: &str = include_str!("usage.txt");

/// Which part of `main` runs a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runs {
    /// `deployment::run`: flags, and a deployment or its database.
    Deployment,
    /// `signin::run`: deployment people, at the identity service.
    SignIn,
    /// The console's recovery, run inside the image.
    Console,
    /// Run from `main`, on source files here.
    Local,
}

/// Every command `ordo` dispatches.
pub const COMMANDS: &[(&str, Runs)] = &[
    ("check", Runs::Local),
    ("plan", Runs::Local),
    ("interface", Runs::Local),
    ("gen", Runs::Local),
    ("ops", Runs::Local),
    ("fix", Runs::Local),
    ("skill", Runs::Local),
    ("dev", Runs::Local),
    ("console", Runs::Console),
    ("login", Runs::SignIn),
    ("logout", Runs::SignIn),
    ("whoami", Runs::SignIn),
    ("people", Runs::SignIn),
    ("apply", Runs::Deployment),
    ("branches", Runs::Deployment),
    ("checkpoint", Runs::Deployment),
    ("clones", Runs::Deployment),
    ("console-key", Runs::Deployment),
    ("deploys", Runs::Deployment),
    ("environments", Runs::Deployment),
    ("evolve", Runs::Deployment),
    ("fleet", Runs::Deployment),
    ("fn", Runs::Deployment),
    ("identity", Runs::Deployment),
    ("import", Runs::Deployment),
    ("introspect", Runs::Deployment),
    ("keys", Runs::Deployment),
    ("migrate", Runs::Deployment),
    ("peers", Runs::Deployment),
    ("promote", Runs::Deployment),
    ("prune", Runs::Deployment),
    ("quota", Runs::Deployment),
    ("rehearsals", Runs::Deployment),
    ("release-check", Runs::Deployment),
    ("restore", Runs::Deployment),
    ("revert", Runs::Deployment),
    ("rollback", Runs::Deployment),
    ("rollout", Runs::Deployment),
    ("secret", Runs::Deployment),
    ("space", Runs::Deployment),
    ("tenant-builds", Runs::Deployment),
    ("touches", Runs::Deployment),
    ("triggers", Runs::Deployment),
    ("usage", Runs::Deployment),
    ("verify", Runs::Deployment),
    ("versions", Runs::Deployment),
    ("windows", Runs::Deployment),
];

/// Where `cmd` runs, or `None` when it is not a command.
pub fn runs(cmd: &str) -> Option<Runs> {
    COMMANDS.iter().find(|(n, _)| *n == cmd).map(|(_, r)| *r)
}

/// The entries of [`USAGE`], each with the lines under it.
fn entries() -> Vec<Vec<&'static str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    let mut open = false;
    for line in USAGE.lines() {
        if line.starts_with("   ") {
            if let (true, Some(entry)) = (open, out.last_mut()) {
                entry.push(line);
            }
        } else {
            open = line.starts_with("  ");
            if open {
                out.push(vec![line]);
            }
        }
    }
    out
}

/// One command's help: its entries, any note that names it, and the exit
/// codes. `None` when the text has no entry for it.
pub fn help_for(cmd: &str) -> Option<String> {
    let mut own = String::new();
    let mut notes = String::new();
    let quoted = format!("`{cmd}`");
    for entry in entries() {
        let mut words = entry[0].split_whitespace();
        let into = match words.next() {
            Some("ordo") if words.next() == Some(cmd) => &mut own,
            Some(w) if w.starts_with("--") && entry[0].contains(&quoted) => &mut notes,
            _ => continue,
        };
        for line in entry {
            into.push_str(line);
            into.push('\n');
        }
    }
    if own.is_empty() {
        return None;
    }
    let codes = USAGE.find("exit codes:").map_or("", |at| &USAGE[at..]);
    Some(format!(
        "usage:\n{own}{notes}\n{codes}`ordo --help` lists every command.\n"
    ))
}

fn is_help(arg: &str) -> bool {
    arg == "--help" || arg == "-h"
}

/// The help a command line asks for, if it asks for any: `Ok` is the text,
/// `Err` says that `ordo help <word>` named no command. Reads nothing.
pub fn help_asked(args: &[String]) -> Option<Result<String, String>> {
    let (first, rest) = args.split_first()?;
    if is_help(first) || first == "help" {
        return Some(match rest.first() {
            Some(cmd) if !is_help(cmd) && cmd != "help" => help_for(cmd)
                .ok_or_else(|| format!("`{cmd}` is not a command; `ordo --help` lists them")),
            _ => Ok(USAGE.to_string()),
        });
    }
    if rest.iter().any(|a| is_help(a)) {
        return help_for(first).map(Ok);
    }
    None
}
