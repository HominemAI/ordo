//! One command line in: the flags, the way in, and the command it names.

use super::apply::apply;
use super::checkpoint::checkpoint;
use super::clones::clones_cmd;
use super::connect::pool_config;
use super::environments::{environments_cmd, promote_cmd};
use super::flags::parse_flags_for;
use super::fleet::{fleet_cmd, touches_cmd};
use super::outcome::Outcome;
use super::prune::prune;
use super::quota::quota;
use super::rehearsals::rehearsals_cmd;
use super::restore::restore;
use super::revert::revert;
use super::rollback::{deploys, rollback};
use super::space::{console_key_cmd, fn_cmd, import_cmd, secret_cmd, space_cmd};
use super::usage::usage;
use super::verify::verify;
use super::versions::versions_cmd;

/// Run one of the three commands. `args` is everything after the verb.
pub fn run(cmd: &str, args: &[String]) -> Outcome {
    run_with(cmd, args, None)
}

/// [`run`], with `input` standing in for standard input. For the commands
/// that read a value from it (`ordo secret set`), so a test can give one.
pub fn run_with_input(cmd: &str, args: &[String], input: &[u8]) -> Outcome {
    run_with(cmd, args, Some(input.to_vec()))
}

fn run_with(cmd: &str, args: &[String], input: Option<Vec<u8>>) -> Outcome {
    // `ordo migrate` is removed; whatever follows it, it refuses naming
    // `ordo evolve` (`crate::migrate::removed`).
    if cmd == "migrate" {
        return crate::migrate::removed();
    }
    let mut flags = match parse_flags_for(cmd, args) {
        Ok(f) => f,
        Err(e) => return Outcome::usage(e),
    };
    // Which way this command may reach the deployment, and the record of a
    // `--direct` use, before anything else runs (`crate::direct`).
    match crate::direct::gate(cmd, &mut flags) {
        Ok(crate::direct::Via::Direct) => flags.direct = true,
        Ok(_) => {}
        Err(refusal) => return refusal,
    }
    // A current-thread runtime: these commands are one sequence of queries
    // each, and a work-stealing pool would buy nothing but threads.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::failed(format!("runtime: {e}")),
    };
    // `plan --against` needs its own runtime (it is one long sequence of
    // probes rather than the short scripts below), so it takes the flags
    // and builds one rather than borrowing this one.
    if cmd == "plan" {
        let Some(path) = flags.positional.first().cloned() else {
            return Outcome::usage(
                "plan --against needs a program (a `.ordo` file or a directory)".into(),
            );
        };
        drop(rt);
        return crate::migrate::run(&path, flags);
    }
    // `keys` builds its own runtime per subcommand — `seal-master` needs
    // none at all (it is a file and an argon2 derivation), and the two that
    // do talk to Postgres also stand up a `PgKeyStore`, which owns a thread
    // and a runtime of its own. Handing them this one would nest runtimes.
    if cmd == "keys" {
        let Some(sub) = flags.positional.first().cloned() else {
            return Outcome::usage(
                "ordo keys <seal-master | init | rewrap-master | status | rotate | reseal | destroy>\n"
                    .into(),
            );
        };
        let cfg = pool_config(&flags);
        drop(rt);
        let mut flags = flags;
        flags.positional.remove(0);
        return crate::keys::run(&sub, flags, cfg);
    }
    // `identity` runs on the blocking stores of `ordo-host`, which own a
    // thread and a runtime each, so it builds its own for the one statement
    // it makes itself rather than nest inside this one.
    // `introspect` reads one table and prints text; it builds its own
    // runtime for the one pool it opens.
    if cmd == "introspect" {
        drop(rt);
        return crate::introspect::run(flags);
    }
    if cmd == "identity" {
        let Some(sub) = flags.positional.first().cloned() else {
            return Outcome::usage("ordo identity <recover>\n".into());
        };
        let cfg = pool_config(&flags);
        drop(rt);
        let mut flags = flags;
        flags.positional.remove(0);
        return crate::identity::run(&sub, flags, cfg);
    }
    if cmd == "release-check" {
        let cfg = pool_config(&flags);
        return rt.block_on(crate::release_check::run(flags, cfg));
    }
    match cmd {
        "verify" => rt.block_on(verify(flags)),
        "checkpoint" => rt.block_on(checkpoint(flags)),
        "revert" => rt.block_on(revert(flags)),
        "apply" => rt.block_on(apply(flags)),
        "rollback" => rt.block_on(rollback(flags)),
        "deploys" => rt.block_on(deploys(flags)),
        "versions" => rt.block_on(versions_cmd(flags)),
        "windows" => rt.block_on(crate::windows::run(flags)),
        "environments" => rt.block_on(environments_cmd(flags)),
        "clones" => rt.block_on(clones_cmd(flags)),
        "branches" => rt.block_on(crate::branches::run(flags)),
        "rehearsals" => rt.block_on(rehearsals_cmd(flags)),
        "tenant-builds" => rt.block_on(crate::tenant_builds::run(flags)),
        "promote" => rt.block_on(promote_cmd(flags)),
        "evolve" => rt.block_on(crate::evolve::run(flags)),
        "rollout" => rt.block_on(crate::rollout::run(flags)),
        "prune" => rt.block_on(prune(flags)),
        "restore" => rt.block_on(restore(flags)),
        "quota" => rt.block_on(quota(flags)),
        "usage" => rt.block_on(usage(flags)),
        "space" => rt.block_on(space_cmd(flags)),
        "console-key" => rt.block_on(console_key_cmd(flags)),
        "secret" => rt.block_on(secret_cmd(flags, input)),
        "fn" => rt.block_on(fn_cmd(flags)),
        "import" => rt.block_on(import_cmd(flags)),
        "fleet" => rt.block_on(fleet_cmd(flags)),
        "touches" => rt.block_on(touches_cmd(flags)),
        "triggers" => rt.block_on(crate::triggers::run(flags)),
        "peers" => rt.block_on(crate::peers::run(flags)),
        _ => Outcome::usage(format!("unknown command `{cmd}`")),
    }
}
