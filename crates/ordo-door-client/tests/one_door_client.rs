//! One door client, one typed error (AGENTS.md rule 9; owner 2026-12-05,
//! `rule-9-the-database-error-loses` ask 3).
//!
//! The console, the CLI, the step door and the peer client call a door
//! through `ordo_door_client::DoorClient`, and every failure is its
//! `DoorError`. This scan reads every crate's non-test source and fails on
//! a second door client or a second door error, on a raw HTTP send to a
//! door's `/op/` path anywhere but the counted exception, and on the text
//! errors the CLI and the step door carried before they moved.

use std::path::{Path, PathBuf};

/// Built so this file never holds the needles it looks for.
fn needle(parts: &[&str]) -> String {
    parts.concat()
}

/// Every crate's `src/`, as (path from `crates/`, text before its first
/// test module).
fn sources() -> Vec<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = std::fs::read_dir(&crates)
        .expect("crates/")
        .map(|e| e.expect("entry").path().join("src"))
        .filter(|p| p.is_dir())
        .collect();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("dir") {
            let p = entry.expect("entry").path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let rel = p
                    .strip_prefix(&crates)
                    .expect("under crates/")
                    .display()
                    .to_string();
                let text = std::fs::read_to_string(&p).expect("read");
                let text = match text.find("#[cfg(test)]") {
                    Some(i) => text[..i].to_string(),
                    None => text,
                };
                out.push((rel, text));
            }
        }
    }
    out
}

const HOME: &str = "ordo-door-client/src/lib.rs";

#[test]
fn the_door_client_and_its_error_are_declared_once() {
    let decls = [
        needle(&["enum ", "DoorError"]),
        needle(&["struct ", "DoorClient"]),
        needle(&["enum ", "StepDoorError"]),
    ];
    let mut found = Vec::new();
    for (file, text) in sources() {
        for d in &decls {
            if text.contains(d.as_str()) && file != HOME {
                found.push(format!("{file}: {d}"));
            }
        }
    }
    // The step door keeps a thin error of its own, holding the door
    // client's `DoorError` whole beside the address it reached.
    found.retain(|f| f != &needle(&["ordo-evolution/src/step_door.rs: enum ", "StepDoorError"]));
    assert!(
        found.is_empty(),
        "a second door client or door error; use ordo_door_client: {found:?}"
    );
}

#[test]
fn a_door_op_is_sent_only_through_the_door_client() {
    let sends = [
        needle(&["http::", "send("]),
        needle(&["TcpStream::", "connect"]),
        needle(&["hyper::", "client"]),
    ];
    let op_path = "/op/";
    // File, and why it may.
    let allowed: &[(&str, &str)] = &[
        (HOME, "the one client"),
        // A granter's live grant feed is a stream, not a call; its error
        // answer is read by `ordo_door_client::answer`.
        ("ordo-peer/src/peer_client.rs", "the live stream"),
    ];
    let mut found = Vec::new();
    for (file, text) in sources() {
        if !text.contains(op_path) || allowed.iter().any(|(f, _)| *f == file) {
            continue;
        }
        for s in &sends {
            if text.contains(s.as_str()) {
                found.push(format!("{file}: {s}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "a door op sent outside ordo_door_client: {found:?}"
    );
}

#[test]
fn the_moved_callers_carry_no_text_errors() {
    let files = [
        "ordo-cli/src/wire.rs",
        "ordo-cli/src/triggers.rs",
        "ordo-evolution/src/step_door.rs",
        "ordo-console/src/door.rs",
    ];
    let needles = [
        // A door answer passed up as a status and text.
        needle(&["(u16, Value), ", "String>"]),
        // A transport failure flattened to its words.
        needle(&["map_err(|e| e.", "to_string())"]),
        needle(&["cause: e.", "to_string()"]),
        needle(&["ordo_blob::", "http"]),
    ];
    let all = sources();
    let mut found = Vec::new();
    for f in files {
        let (_, text) = all
            .iter()
            .find(|(file, _)| file == f)
            .unwrap_or_else(|| panic!("{f} is gone; update this scan"));
        for n in &needles {
            if text.contains(n.as_str()) {
                found.push(format!("{f}: {n}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn the_identity_service_is_reached_only_through_the_door_client() {
    // The CLI's sign-in and the console's identity calls had a transport
    // and an error each; both send through `DoorClient` now and keep its
    // `DoorError` whole. So does the one client to the key set, which the
    // door and the console both hold.
    let files = [
        "ordo-identity-keys/src/lib.rs",
        "ordo-signin/src/identity_keys.rs",
        "ordo-cli/src/signin.rs",
        "ordo-cli/src/people.rs",
        "ordo-console/src/identity.rs",
    ];
    let needles = [
        needle(&["ordo_blob::", "http"]),
        needle(&["hyper::", "client"]),
        needle(&["TcpStream::", "connect"]),
        needle(&["tokio_", "rustls"]),
        needle(&["enum ", "IdentityError"]),
        needle(&["struct ", "ServiceUrl"]),
        needle(&["fn ", "is_loopback"]),
    ];
    let all = sources();
    let mut found = Vec::new();
    for f in files {
        let (_, text) = all
            .iter()
            .find(|(file, _)| file == f)
            .unwrap_or_else(|| panic!("{f} is gone; update this scan"));
        for n in &needles {
            if text.contains(n.as_str()) {
                found.push(format!("{f}: {n}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:?}");
}
