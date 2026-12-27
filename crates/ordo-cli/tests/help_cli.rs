//! Every command answers `--help` with its own usage, and reads nothing to
//! do it.

use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use ordo_cli::commands::{COMMANDS, USAGE};

/// `ordo <args>` in an empty directory, with a database that cannot be
/// reached. Returns the output and whether the directory stayed empty.
fn ordo(args: &[&str]) -> (Output, bool) {
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ordo-help-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let out = Command::new(env!("CARGO_BIN_EXE_ordo"))
        .args(args)
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("ORDO_CONFIG_DIR", &dir)
        .env("ORDO_PG_HOST", "no-such-host.invalid")
        .output()
        .expect("run ordo");
    let empty = std::fs::read_dir(&dir).expect("read").next().is_none();
    std::fs::remove_dir_all(&dir).expect("remove the scratch directory");
    (out, empty)
}

#[test]
fn every_command_answers_help_and_reads_nothing() {
    for (cmd, _) in COMMANDS {
        for args in [
            vec![*cmd, "--help"],
            vec![*cmd, "-h"],
            // With a path that does not exist: it is never opened.
            vec![*cmd, "no-such-file.ordo", "--help"],
            vec!["help", *cmd],
        ] {
            let (out, empty) = ordo(&args);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
            assert!(
                stdout.contains(&format!("\n  ordo {cmd} "))
                    || stdout.contains(&format!("\n  ordo {cmd}\n")),
                "{args:?} does not show `ordo {cmd}`:\n{stdout}"
            );
            assert!(stdout.contains("exit codes:"), "{args:?}: {stdout}");
            assert!(stderr.is_empty(), "{args:?}: {stderr}");
            assert!(empty, "{args:?} wrote a file");
        }
    }
}

#[test]
fn every_entry_of_the_usage_text_is_a_command() {
    for line in USAGE.lines() {
        if let Some(rest) = line.strip_prefix("  ordo ") {
            let cmd = rest.split_whitespace().next().unwrap_or("");
            assert!(
                COMMANDS.iter().any(|(n, _)| *n == cmd),
                "`ordo {cmd}` is in usage.txt and not in COMMANDS"
            );
        }
    }
}

#[test]
fn the_bare_help_flags_print_every_command() {
    for args in [["--help"], ["-h"], ["help"]] {
        let (out, _) = ordo(&args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), USAGE, "{args:?}");
    }
    let (out, _) = ordo(&["help", "frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_flag_is_not_opened_as_a_file() {
    for cmd in ["check", "plan", "interface", "ops", "dev"] {
        let (out, empty) = ordo(&[cmd, "--verbos"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{cmd}: {stderr}");
        assert!(
            stderr.contains("`--verbos` is not a file"),
            "{cmd}: {stderr}"
        );
        assert!(empty, "{cmd} wrote a file");
    }
}
