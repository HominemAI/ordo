//! The names of the recovery ops and the closed lists they take, and the
//! handle the host fills with [`Recovery`] once it exists. The ops themselves
//! are the host's `identity_ops`; these names are here so the registry, the
//! gates and the specs can name an op without naming the code that runs it.

use std::sync::{Arc, OnceLock};

use crate::recovery::Recovery;

pub const RECOVER: &str = "std.identity.recover";
pub const RECOVERY_TICKET: &str = "std.identity.recoveryTicket";
pub const CANCEL_RECOVERY: &str = "std.identity.cancelRecovery";
pub const SUCCEED_OWNER: &str = "std.space.succeedOwner";
/// A tenant owner recovers a member the tenant created (R6).
pub const RECOVER_MEMBER: &str = "std.space.recoverMember";
/// A tenant chooses whether a recovered person is held (R6).
pub const SET_RECOVERY_POLICY: &str = "std.space.setRecoveryPolicy";
/// Another deployment owner approves a case or a succession (R7).
pub const APPROVE_RECOVERY: &str = "std.identity.approveRecovery";
/// Another owner of the tenant approves a member's recovery (R7).
pub const APPROVE_MEMBER_RECOVERY: &str = "std.space.approveMemberRecovery";
/// A tenant's manager objects to a case about its owner, which pauses it.
pub const OBJECT_TO_CASE: &str = "std.space.objectToCase";
/// The deployment owner resolves the objections to a case: resume or cancel.
pub const RESOLVE_OBJECTION: &str = "std.identity.resolveObjection";
/// The open recoveries through the door and successions, with objections.
pub const OPEN_CASES: &str = "std.identity.openCases";
/// The deployment owner closes a completed recovery's contest window early.
pub const CLOSE_CONTEST: &str = "std.identity.closeContest";

/// Every recovery op, for registration and for the owner-only list.
pub const OPS: [&str; 12] = [
    RECOVER,
    RECOVERY_TICKET,
    CANCEL_RECOVERY,
    SUCCEED_OWNER,
    RECOVER_MEMBER,
    SET_RECOVERY_POLICY,
    APPROVE_RECOVERY,
    APPROVE_MEMBER_RECOVERY,
    OBJECT_TO_CASE,
    RESOLVE_OBJECTION,
    OPEN_CASES,
    CLOSE_CONTEST,
];

/// The classes of evidence a case may name. A closed list: no free text
/// enters the stream.
pub const EVIDENCE: &[&str] = &[
    "vouched-by-members",
    "verified-out-of-band",
    "contract-holder",
    "host-break-glass",
];

/// The reasons a case may be cancelled for.
pub const CANCEL_REASONS: &[&str] = &["opened-in-error", "not-verified", "person-withdrew"];

/// Recovery, filled in once it exists. The platform ops are built before the
/// authentication state that owns recovery, so they hold this and the runtime
/// sets it when recovery is wired.
pub type RecoveryHandle = Arc<OnceLock<Arc<Recovery>>>;
