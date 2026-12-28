//! Every door refusal is recorded in the security stream.
//!
//! `AccessChecker::check` records its own denials. A refusal the door makes
//! before it (no token, an op nobody registered, a download that is off or
//! closed to the caller) must go through `router::door_refusal` or
//! `router::recorded`, which call `AccessChecker::record_refusal`. This scan
//! holds the door's sources to that:
//!
//! 1. the bare `door_denial` is called only by the three functions that wrap
//!    it;
//! 2. `denied_after_check` is called only right after `check` denied (and the
//!    follow-up questions asked after it, `versions_disagree` among them) or
//!    the token gate closed a share grant, both of which recorded already;
//! 3. an `ErrorCode::AccessDenied` built anywhere else is inside a
//!    `recorded(` call, or is one of the few named below with the place that
//!    records it.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .to_path_buf()
}

const SOURCES: &[&str] = &[
    "ordo-api/src/router.rs",
    "ordo-api/src/download.rs",
    "ordo-api/src/blob.rs",
    "ordo-host/src/blob.rs",
    "ordo-host/src/serve.rs",
];

/// `AccessDenied` answers recorded somewhere other than at the line, each
/// with where. A new one is added here only with its recording place.
const RECORDED_ELSEWHERE: &[(&str, &str)] = &[
    // `door_denial` itself: every caller is held by rules 1 and 2.
    (
        "ordo-api/src/router.rs",
        "ApiError::new(ErrorCode::AccessDenied, message).with_op(op_name)",
    ),
    // A grant a move killed (`plan-versions.md` §2.5): asked only after
    // `check` denied it, and `check` records that denial as
    // `GrantKilledByMove`.
    ("ordo-api/src/router.rs", "state.access.grant_killed("),
    // Another deployment's call the granter refused by name (G3): asked only
    // after `check` denied it, and `check` records that denial as
    // `PeerTokenRefused`, `GranteeNotGranted` or `PeerLoop`.
    ("ordo-api/src/router.rs", "state.access.peer_refused("),
    // A deployment token at a door with no identity service, or an app token
    // on the deployment's own op under `ordo dev`: asked only
    // after `check` denied it, and `check` records that denial.
    (
        "ordo-api/src/router.rs",
        "state.access.needs_deployment_token(token, space, op)",
    ),
    (
        "ordo-host/src/serve.rs",
        "state.access.needs_deployment_token(&token, space, op)",
    ),
    // `GET /live` with a token nobody signed: `token_known` records it.
    ("ordo-api/src/router.rs", "state.access.token_known(token)"),
    // The platform surfaces' one answer: after `authorize_in`, which
    // records a missing token, and `check`, which records the rest.
    (
        "ordo-host/src/serve.rs",
        "ApiError::new(ErrorCode::AccessDenied, \"not permitted\")",
    ),
    // A visitor and a file whose field is not public: `blob_get` records it
    // when the port answers this.
    (
        "ordo-host/src/blob.rs",
        "ApiError::new(ErrorCode::AccessDenied, \"missing bearer token\")",
    ),
];

fn code_lines(text: &str) -> Vec<&str> {
    // Stop at the unit tests: they build refusals to check them.
    let end = text.find("#[cfg(test)]").unwrap_or(text.len());
    text[..end].lines().collect()
}

fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//")
}

#[test]
fn every_door_refusal_is_recorded() {
    let mut problems = Vec::new();
    for rel in SOURCES {
        let path = root().join(rel);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let lines = code_lines(&text);
        let mut current_fn = "";
        for (i, line) in lines.iter().enumerate() {
            if is_comment(line) {
                continue;
            }
            if let Some(at) = line.find("fn ") {
                let name = &line[at + 3..];
                current_fn = name.split(['(', '<']).next().unwrap_or("").trim();
            }
            let before = &lines[i.saturating_sub(10)..=i];
            let window = before.join("\n");
            if line.contains("door_denial(")
                && !line.contains("fn door_denial")
                && !matches!(current_fn, "denied_after_check" | "door_refusal")
            {
                problems.push(format!(
                    "{rel}:{}: bare door_denial: use door_refusal, or denied_after_check \
                     after check denied",
                    i + 1
                ));
            }
            if line.contains("denied_after_check(") && !line.contains("fn denied_after_check") {
                let near = &lines[i.saturating_sub(4)..=i].join("\n");
                if !(near.contains("AccessDecision::Deny")
                    || near.contains("TokenGate::ShareNotLive")
                    || near.contains("not_ready(")
                    || near.contains("presence_required(")
                    || near.contains("versions_disagree("))
                {
                    problems.push(format!(
                        "{rel}:{}: denied_after_check without a check or gate denial before it",
                        i + 1
                    ));
                }
            }
            if line.contains("ErrorCode::AccessDenied") {
                let elsewhere = RECORDED_ELSEWHERE.iter().any(|(file, needle)| {
                    file == rel
                        && (window.contains(needle) || {
                            let after = &lines[i..(i + 4).min(lines.len())].join("\n");
                            after.contains(needle)
                        })
                });
                if !window.contains("recorded(") && !elsewhere {
                    problems.push(format!(
                        "{rel}:{}: an access_denied answer that is not recorded: build it \
                         inside router::recorded, or name where it is recorded in \
                         RECORDED_ELSEWHERE",
                        i + 1
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The scan must see something to hold: the recording path exists and is
/// called at the door.
#[test]
fn the_recording_path_is_in_use() {
    let router = std::fs::read_to_string(root().join("ordo-api/src/router.rs")).unwrap();
    assert!(router.contains("state.access.record_refusal("));
    assert!(
        router.matches("door_refusal(").count() >= 8,
        "door_refusal is barely used"
    );
    let download = std::fs::read_to_string(root().join("ordo-api/src/download.rs")).unwrap();
    assert!(download.contains("DoorRefusal::DownloadOff"));
    assert!(download.contains("DoorRefusal::DownloadNotForCaller"));
}

/// Every gate on `AccessChecker` is required. A default could only answer
/// "let it through", and a wrapper that forgot to forward it would hold that
/// gate open with nothing to show for it.
#[test]
fn no_access_gate_has_a_default() {
    let spec = std::fs::read_to_string(root().join("ordo-api/src/spec.rs")).unwrap();
    let start = spec.find("pub trait AccessChecker").expect("the trait");
    let body = &spec[start..start + spec[start..].find("\n}\n").expect("its end")];
    let gates = body
        .lines()
        .filter(|l| l.starts_with("    fn ") || l.starts_with("    async fn "))
        .count();
    assert!(gates >= 15, "the scan found only {gates} methods");
    let bodies: Vec<&str> = body
        .lines()
        .skip(1)
        .filter(|l| !l.trim_start().starts_with("//") && l.contains('{'))
        .collect();
    assert!(
        bodies.is_empty(),
        "an access gate with a default is off in every wrapper that forgets it; \
         make it required, and give the tests' answer in access_fakes, below the trait: {bodies:?}"
    );
}
