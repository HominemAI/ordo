//! The commands' flags, parsed once.

use std::collections::BTreeMap;

/// The three commands' flags, parsed once.
///
/// Deliberately tiny and deliberately strict: an unknown flag is a usage
/// error rather than something ignored. A typo'd `--spce` that silently
/// verified the wrong space would be the worst possible failure of a tool
/// whose whole job is to tell you the truth about your history.
#[derive(Default)]
pub struct Flags {
    pub(crate) positional: Vec<String>,
    pub(crate) named: BTreeMap<String, String>,
    pub(crate) switches: Vec<String>,
    /// Every `--flag value` pair in the order it was typed, so a flag that
    /// is **repeatable** keeps all of its values. `named` holds the last of
    /// each, which is what every single-valued flag wants.
    pub(crate) repeated: Vec<(String, String)>,
    /// `--direct` was typed and recorded ([`crate::direct::gate`]): the
    /// command may open the database even when `ORDO_HOST` is set.
    pub(crate) direct: bool,
}

const SWITCHES: &[&str] = &[
    "--from-genesis",
    "--dry-run",
    "--no-activate",
    "--bump",
    "--remove-landed-prev",
    "--no-wait",
    "--apply",
    "--record",
    "--unattested",
    "--again",
    "--objects",
    "--tenant",
    // `ordo verify --deployment`: the deployment's own security stream,
    // which names no space and so takes no value.
    "--deployment",
    // `ordo checkpoint --security`: which of the two artifacts to sign. A
    // switch and not a value, because there are exactly two artifacts and
    // each has its own key, its own table and its own flags already.
    "--security",
    // `ordo verify --identity`: reconcile every link in `$authenticator`
    // against the deployment's signed security stream.
    "--identity",
    // `ordo triggers deregister --force`: retire a listener the running
    // deployment has not confirmed orphaned.
    "--force",
    // `--direct`: open the database from this machine (`crate::direct`).
    "--direct",
    // `ordo keys seal-master --from-env`: seal the key ORDO_MASTER_KEY
    // already holds instead of minting one, so a deployment leaving the env
    // provider re-wraps nothing.
    "--from-env",
];

/// Switches one command takes that another takes a value for:
/// `ordo versions diff --source` shows the source alone, and `ordo restore
/// --source <dir>` names where to restore from.
fn command_switches(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "versions" => &["--source", "--schema", "--clear"],
        "windows" => &["--all"],
        "checkpoint" => &["--keys", "--fresh"],
        "evolve" => &[
            "--run",
            "--list",
            "--failures",
            "--orphans",
            "--revert",
            "--close-soak",
            "--one-way",
        ],
        "rollout" => &["--clear", "--share-partners"],
        "release-check" => &["--json", "--override"],
        _ => &[],
    }
}

pub(super) fn parse_flags_for(cmd: &str, args: &[String]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(name) = a.strip_prefix("--") {
            let flag = format!("--{name}");
            if SWITCHES.contains(&flag.as_str()) || command_switches(cmd).contains(&flag.as_str()) {
                f.switches.push(flag);
                continue;
            }
            let value = it
                .next()
                .ok_or_else(|| format!("`{flag}` needs a value"))?
                .clone();
            f.repeated.push((flag.clone(), value.clone()));
            f.named.insert(flag, value);
        } else {
            f.positional.push(a.clone());
        }
    }
    Ok(f)
}

impl Flags {
    pub(crate) fn require(&self, name: &str) -> Result<&str, String> {
        self.named
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| format!("`{name}` is required"))
    }

    /// One named flag's value, when it was given.
    ///
    /// `pub(crate)` rather than exposing `named`, so a reader of this
    /// struct can still see every place a flag is consulted.
    pub(crate) fn named_value(&self, name: &str) -> Option<&str> {
        self.named.get(name).map(String::as_str)
    }

    /// Every value given for a repeatable flag, in order.
    pub(crate) fn all_values(&self, name: &str) -> Vec<&str> {
        self.repeated
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }

    /// The context for a sign-in this command makes, with the identity
    /// limit flags it was given (`--identity-timeout-secs`,
    /// `--identity-max-answer-bytes`).
    pub(crate) fn sign_in_ctx(&self) -> crate::signin::Ctx {
        crate::signin::Ctx::from_process_with(crate::signin::LimitFlags::from_reader(&|n| {
            self.named_value(n).map(str::to_string)
        }))
    }

    /// Refuse anything this command does not understand.
    /// Refuse any flag not in `allowed`. A command that takes `--host`
    /// talks to the door, so it takes the door's bound too
    /// (`--door-timeout-secs`, [`crate::wire::DOOR_TIMEOUT_FLAG`]) and its
    /// answer size (`--door-max-answer-bytes`).
    pub(crate) fn only(&self, allowed: &[&str]) -> Result<(), String> {
        let door = allowed.contains(&"--host");
        for k in self.named.keys().chain(self.switches.iter()) {
            if door
                && (k == crate::wire::DOOR_TIMEOUT_FLAG
                    || k == crate::wire::DOOR_MAX_ANSWER_FLAG
                    || k == crate::signin::IDENTITY_TIMEOUT_FLAG
                    || k == crate::signin::IDENTITY_MAX_ANSWER_FLAG)
            {
                continue;
            }
            if !allowed.contains(&k.as_str()) {
                return Err(format!("unknown flag `{k}` for this command"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod switch_tests {
    use super::parse_flags_for;

    /// `ordo evolve --failures --tenant <id>`: `--failures` is a switch, so
    /// `--tenant` is not read as its value, and the tenant is the one
    /// positional, as `ordo evolve --tenant <id>` reads it.
    #[test]
    fn evolve_failures_is_a_switch() {
        let args: Vec<String> = ["--failures", "--tenant", "spc_1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let flags = parse_flags_for("evolve", &args).expect("parses");
        assert!(flags.has("--failures") && flags.has("--tenant"));
        assert_eq!(flags.positional, ["spc_1".to_string()]);
    }
}
