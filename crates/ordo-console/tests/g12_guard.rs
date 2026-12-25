//! G12's guard (`plan-console.md` 7, step 9): **every console write through
//! the door leaves a record.**
//!
//! It lists every door op the console calls, from the console's own
//! source, and holds each to one of two rules:
//!
//! - a **read** is a read in `ordo-host`'s own spec (`OpKind::Read`);
//! - a **write** names the act it records, the `ordo-host` source that
//!   records it, and the `ordo-host` test that drives the op and asserts the
//!   record. The act must appear in both.
//!
//! A new op the console calls fails here until it is placed in [`CALLS`].
//!
//! Settings changes are runtime-side (the supervisor's revisions and the
//! console's audit log), not door ops, so they are not listed here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ordo_api::OpKind;

/// How a door op the console calls is held to the rule.
enum Rule {
    Read,
    /// The act word the record carries, the source file (under `crates/`) that
    /// records it and the `ordo-host/tests` file that asserts it.
    Write {
        act: &'static str,
        src: &'static str,
        test: &'static str,
    },
}

use Rule::{Read, Write};

/// Every door op the console calls.
const CALLS: &[(&str, Rule)] = &[
    // Console key (step 3).
    ("std.deployment.consoleKeys", Read),
    (
        "std.deployment.addConsoleKey",
        Write {
            act: "added",
            src: "ordo-host/src/signin_ops/console_key_ops.rs",
            test: "console_key.rs",
        },
    ),
    (
        "std.deployment.revokeConsoleKey",
        Write {
            act: "revoked",
            src: "ordo-host/src/signin_ops/console_key_ops.rs",
            test: "console_key.rs",
        },
    ),
    // Deploys (step 4).
    ("std.deployment.versions", Read),
    // A plan stores nothing: it is declared a write so it asks for a touch,
    // and it has no act to record.
    ("std.deployment.plan", Read),
    (
        "std.deployment.apply",
        Write {
            act: "applied",
            src: "ordo-host/src/evolution_ops/apply_op.rs",
            test: "deploy_apply.rs",
        },
    ),
    (
        "std.deployment.activate",
        Write {
            act: "activated",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "deploy_apply.rs",
        },
    ),
    // Revoking a version (versions increment 2b, owner 2026-11-04).
    ("std.deployment.revoked", Read),
    (
        "std.deployment.revoke",
        Write {
            act: "revoked",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_revoke.rs",
        },
    ),
    (
        "std.deployment.unrevoke",
        Write {
            act: "unrevoked",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_revoke.rs",
        },
    ),
    // Maintenance windows (owner, 2026-11-04).
    ("std.deployment.windows", Read),
    // The Rollouts screen (versions increments 10 and 10c). Four-part
    // names: the scan finds every `std.` name, whatever its length.
    ("std.deployment.rollout.status", Read),
    (
        "std.deployment.rollout.start",
        Write {
            act: "rollout-started",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.resume",
        Write {
            act: "rollout-resumed",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.skip",
        Write {
            act: "rollout-skipped",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.retry",
        Write {
            act: "rollout-retried",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.abort",
        Write {
            act: "rollout-aborted",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.finish",
        Write {
            act: "rollout-finished",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    (
        "std.deployment.rollout.hold",
        Write {
            act: "rollout-held",
            src: "ordo-evolution/src/rollouts.rs",
            test: "rollouts.rs",
        },
    ),
    // The Moves screen (versions increments 7 and 11a).
    ("std.deployment.rollbackCheck", Read),
    (
        "std.deployment.revertSoak",
        Write {
            act: "soak-reverted",
            src: "ordo-evolution/src/evolve.rs",
            test: "prev_rename.rs",
        },
    ),
    (
        "std.deployment.closeSoak",
        Write {
            act: "soak-closed",
            src: "ordo-evolution/src/evolve.rs",
            test: "prev_rename.rs",
        },
    ),
    // The Tenant builds screen (versions increment 16).
    ("std.deployment.tenantBuilds", Read),
    (
        "std.deployment.setTenantBuild",
        Write {
            act: "tenant-build-set",
            src: "ordo-evolution/src/tenant_builds.rs",
            test: "tenant_builds.rs",
        },
    ),
    (
        "std.deployment.joinTenantBuild",
        Write {
            act: "tenant-build-joined",
            src: "ordo-evolution/src/tenant_builds.rs",
            test: "tenant_builds.rs",
        },
    ),
    (
        "std.deployment.leaveTenantBuild",
        Write {
            act: "tenant-build-left",
            src: "ordo-evolution/src/tenant_builds.rs",
            test: "tenant_builds.rs",
        },
    ),
    (
        "std.deployment.removeTenantBuild",
        Write {
            act: "tenant-build-removed",
            src: "ordo-evolution/src/tenant_builds.rs",
            test: "tenant_builds.rs",
        },
    ),
    // Version settings (owner, 2026-11-05: they live in Ordo).
    ("std.deployment.versionSettings", Read),
    (
        "std.deployment.setVersionSetting",
        Write {
            act: "version-setting",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_settings.rs",
        },
    ),
    // The chain of environments (versions increment 4a).
    ("std.deployment.environments", Read),
    (
        "std.deployment.registerEnvironment",
        Write {
            act: "environment-registered",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "environments.rs",
        },
    ),
    ("std.deployment.versionSource", Read),
    (
        "std.deployment.setOwnEnvironment",
        Write {
            act: "environment-own",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    (
        "std.deployment.removeEnvironment",
        Write {
            act: "environment-removed",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    (
        "std.deployment.renameEnvironment",
        Write {
            act: "environment-renamed",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    (
        "std.deployment.promote",
        Write {
            act: "promoted",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    (
        "std.deployment.setEnvironmentDoor",
        Write {
            act: "environment-door",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    (
        "std.deployment.setPromotionSetting",
        Write {
            act: "promotion-setting",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "promotion.rs",
        },
    ),
    // A tenant's version, moved from the Tenants screen.
    (
        "std.deployment.pin",
        Write {
            act: "pinned",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_pins.rs",
        },
    ),
    (
        "std.deployment.moveOffRevoked",
        Write {
            act: "moved-off-revoked",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_moves.rs",
        },
    ),
    (
        "std.deployment.setMoveTarget",
        Write {
            act: "move-target",
            src: "ordo-host/src/evolution_ops/deploy_ops.rs",
            test: "versions_moves.rs",
        },
    ),
    // The touches tenants may choose (owner, 2026-11-05).
    ("std.deployment.tenantTouches", Read),
    (
        "std.deployment.exposeTouch",
        Write {
            act: "tenant-touch-exposed",
            src: "ordo-host/src/tenant_touches.rs",
            test: "tenant_touches.rs",
        },
    ),
    (
        "std.deployment.setWindow",
        Write {
            act: "window-set",
            src: "ordo-evolution/src/window_ops.rs",
            test: "windows.rs",
        },
    ),
    (
        "std.deployment.deleteWindow",
        Write {
            act: "window-deleted",
            src: "ordo-evolution/src/window_ops.rs",
            test: "windows.rs",
        },
    ),
    (
        "std.deployment.skipWindow",
        Write {
            act: "window-skipped",
            src: "ordo-evolution/src/window_ops.rs",
            test: "windows.rs",
        },
    ),
    (
        "std.deployment.deleteSkip",
        Write {
            act: "skip-deleted",
            src: "ordo-evolution/src/window_ops.rs",
            test: "windows.rs",
        },
    ),
    // Tenants (step 5).
    ("std.deployment.tenants", Read),
    (
        "std.space.create",
        Write {
            act: "tenant-created",
            src: "ordo-host/src/tenant_ops/create.rs",
            test: "deployment_tenants.rs",
        },
    ),
    (
        "std.space.reap",
        Write {
            act: "space_reaped",
            src: "ordo-host/src/tenant_ops/reap_op.rs",
            test: "deployment_tenants.rs",
        },
    ),
    (
        "std.deployment.pauseTenant",
        Write {
            act: "tenant-paused",
            src: "ordo-host/src/pause.rs",
            test: "deployment_tenants.rs",
        },
    ),
    (
        "std.deployment.resumeTenant",
        Write {
            act: "tenant-resumed",
            src: "ordo-host/src/pause.rs",
            test: "deployment_tenants.rs",
        },
    ),
    (
        "std.space.export",
        Write {
            act: "space_exported",
            src: "ordo-host/src/tenant_ops/exit_ops.rs",
            test: "exit_ops.rs",
        },
    ),
    (
        "std.space.delete",
        Write {
            act: "space_erased",
            src: "ordo-host/src/tenant_ops/exit_ops.rs",
            test: "exit_ops.rs",
        },
    ),
    (
        "std.space.attachBucket",
        Write {
            act: "bucket_attached",
            src: "ordo-host/src/bucket_ops.rs",
            test: "attach_bucket.rs",
        },
    ),
    (
        "std.space.detachBucket",
        Write {
            act: "bucket_detached",
            src: "ordo-host/src/bucket_ops.rs",
            test: "attach_bucket.rs",
        },
    ),
    // Settings (step 6): a read; changes go through the supervisor.
    ("std.deployment.settings", Read),
    // Usage (step 7).
    ("std.deployment.quotas", Read),
    ("std.deployment.observedCost", Read),
    (
        "std.deployment.setQuota",
        Write {
            act: "quota-set",
            src: "ordo-host/src/quotas.rs",
            test: "deployment_quotas.rs",
        },
    ),
    // Shares, links, security log (step 9).
    ("std.space.links", Read),
    ("std.space.shares", Read),
    ("std.deployment.securityEvents", Read),
    (
        "std.space.revokeLink",
        Write {
            act: "link-revoked",
            src: "ordo-host/src/share_links.rs",
            test: "share_links.rs",
        },
    ),
    (
        "std.space.revokeShare",
        Write {
            act: "share-revoked",
            src: "ordo-host/src/share_ops.rs",
            test: "sharing.rs",
        },
    ),
    // Grantees (federation I8). A change records `grantee-let-in` or
    // `grantee-turned-off`.
    ("std.space.grantees", Read),
    (
        "std.space.setGrantee",
        Write {
            act: "grantee-let-in",
            src: "ordo-peer/src/space_grantees.rs",
            test: "peer_grantees.rs",
        },
    ),
    // People (step 8).
    ("std.space.members", Read),
    ("std.space.grants", Read),
    ("std.space.groupMembers", Read),
    ("std.space.callableBy", Read),
    ("std.space.groups", Read),
    ("std.space.callersOf", Read),
    (
        "std.space.invite",
        Write {
            act: "invitation-issued",
            src: "ordo-host/src/signin_ops/invite_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.setRole",
        Write {
            act: "member-role-changed",
            src: "ordo-host/src/signin_ops/member_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.remove",
        Write {
            act: "member-removed",
            src: "ordo-host/src/signin_ops/member_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.addToGroup",
        Write {
            act: "group-member-added",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    // People, the rest (step 8b).
    ("std.space.invitations", Read),
    ("std.space.profile", Read),
    ("std.space.admission", Read),
    (
        "std.space.suspend",
        Write {
            act: "MembershipSuspended",
            src: "ordo-host/src/signin_ops/member_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.reinstate",
        Write {
            act: "MembershipReactivated",
            src: "ordo-host/src/signin_ops/member_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.createGroup",
        Write {
            act: "group-created",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.deleteGroup",
        Write {
            act: "group-deleted",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.removeFromGroup",
        Write {
            act: "group-member-removed",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.setOpAccess",
        Write {
            act: "profile-op-set",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.resetOpAccess",
        Write {
            act: "profile-op-reset",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.setMemberAccess",
        Write {
            act: "profile-member-set",
            src: "ordo-host/src/signin_ops/profile_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.revokeInvitation",
        Write {
            act: "invitation-revoked",
            src: "ordo-host/src/signin_ops/invite_ops.rs",
            test: "people_reads.rs",
        },
    ),
    (
        "std.space.setAdmission",
        Write {
            act: "admission-policy-set",
            src: "ordo-host/src/signin_ops/admission_ops.rs",
            test: "admission.rs",
        },
    ),
    // Recovery: the act is recorded by `Recovery::record_split`.
    (
        "std.space.recoverMember",
        Write {
            act: "opened",
            src: "ordo-signin/src/recovery.rs",
            test: "recovery_ops.rs",
        },
    ),
    (
        "std.space.approveMemberRecovery",
        Write {
            act: "approved",
            src: "ordo-signin/src/recovery.rs",
            test: "recovery_ops.rs",
        },
    ),
    (
        "std.space.setRecoveryPolicy",
        Write {
            act: "policy-set",
            src: "ordo-host/src/signin_ops/identity_ops.rs",
            test: "recovery_ops.rs",
        },
    ),
    // Owner succession (owner, 2026-10-24), in the deployment's own space.
    ("std.identity.openCases", Read),
    (
        "std.space.succeedOwner",
        Write {
            act: "owner-succeeded",
            src: "ordo-signin/src/recovery.rs",
            test: "recovery_ops.rs",
        },
    ),
    (
        "std.identity.resolveObjection",
        Write {
            act: "objection-resolved",
            src: "ordo-signin/src/recovery.rs",
            test: "recovery_ops.rs",
        },
    ),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("readable").flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every op-shaped `"std.<...>"` literal in `code`: `std.` then two or
/// more dot-separated names of letters, digits and `_`, so a name of any
/// length (`std.deployment.rollout.start`) is found.
fn ops_in(code: &str) -> BTreeSet<String> {
    let mut ops = BTreeSet::new();
    for (i, _) in code.match_indices("\"std.") {
        let rest = &code[i + 1..];
        let end = rest.find('"').unwrap_or(0);
        let lit = &rest[..end];
        let parts: Vec<&str> = lit.split('.').collect();
        let op_shaped = parts.len() >= 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if op_shaped {
            ops.insert(lit.to_string());
        }
    }
    ops
}

/// Every op-shaped literal in the console's own source, outside its unit
/// tests.
fn ops_the_console_calls() -> BTreeSet<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut ops = BTreeSet::new();
    for f in files {
        let text = std::fs::read_to_string(&f).expect("readable");
        let code = text.split("#[cfg(test)]").next().unwrap_or("");
        ops.extend(ops_in(code));
    }
    ops
}

/// The ops in `called` that [`CALLS`] does not place.
fn unplaced(called: BTreeSet<String>) -> Vec<String> {
    let placed: BTreeSet<&str> = CALLS.iter().map(|(op, _)| *op).collect();
    called
        .into_iter()
        .filter(|op| !placed.contains(op.as_str()))
        .collect()
}

fn host(path: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ordo-host")
        .join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[test]
fn every_door_op_the_console_calls_is_placed() {
    let unplaced = unplaced(ops_the_console_calls());
    assert!(
        unplaced.is_empty(),
        "the console calls door ops G12's guard has not placed: {unplaced:?}. Add each to \
         CALLS as a read, or as a write with the act it records and the ordo-host test that \
         asserts the record"
    );
}

/// **No op name's shape escapes the scan.** A three-part and a four-part
/// name are found; a name the list does not place fails the guard, whatever
/// its length. Text that is not an op name is not taken for one.
#[test]
fn an_op_of_any_length_missing_from_the_list_fails_the_guard() {
    let code = r#"
        pub const A: &str = "std.deployment.rollout.pause";
        pub const B: &str = "std.space.members";
        pub const C: &str = "std.deployment.rollout.start";
        let not = "std.";
        let nor = "std..x.y";
        let prose = "std.deployment.tenants lists them";
    "#;
    let found = ops_in(code);
    assert_eq!(
        found.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "std.deployment.rollout.pause",
            "std.deployment.rollout.start",
            "std.space.members"
        ],
    );
    assert_eq!(unplaced(found), ["std.deployment.rollout.pause"]);
    // The console's own rollout ops are found by the scan, so each is held.
    let called = ops_the_console_calls();
    for op in [
        "std.deployment.rollout.status",
        "std.deployment.rollout.start",
        "std.deployment.rollout.hold",
    ] {
        assert!(
            called.contains(op),
            "{op} not found in the console's source"
        );
    }
}

#[test]
fn every_read_is_a_read_at_the_door_and_every_write_is_a_change() {
    let specs = ordo_host::platform_ops::specs();
    for (op, rule) in CALLS {
        let spec = specs
            .iter()
            .find(|s| s.name == *op)
            .unwrap_or_else(|| panic!("{op} is not a door op"));
        match rule {
            // `plan` is declared a write so that it asks for a touch, and
            // stores nothing.
            Read if *op == "std.deployment.plan" => {}
            Read => assert!(
                matches!(spec.kind, OpKind::Read),
                "{op} is placed as a read and the door declares it a change: it needs a record"
            ),
            Write { .. } => assert!(
                matches!(spec.kind, OpKind::Write | OpKind::Delete),
                "{op} is placed as a write and the door declares it a read"
            ),
        }
    }
}

#[test]
fn every_write_records_its_act_and_a_test_asserts_it() {
    let mut missing = Vec::new();
    for (op, rule) in CALLS {
        let Write { act, src, test } = rule else {
            continue;
        };
        let code = host(&format!("../{src}"));
        // An act built from two words (`bucket_{verb}`) is found by both.
        let built = act.split_once('_').is_some_and(|(stem, word)| {
            code.contains(&format!("\"{stem}_")) && code.contains(&format!("\"{word}\""))
        });
        if !code.contains(act) && !built {
            missing.push(format!("{op}: {src} records no `{act}`"));
        }
        if !host(&format!("tests/{test}")).contains(act) {
            missing.push(format!(
                "{op}: ordo-host/tests/{test} does not assert the `{act}` record"
            ));
        }
    }
    assert!(missing.is_empty(), "G12 gaps: {missing:#?}");
}
