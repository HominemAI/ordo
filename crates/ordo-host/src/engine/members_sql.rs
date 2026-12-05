//! The statement every directory reads `members` with. A leaf: the routed
//! directory reads with it without naming the engine.

/// The statement every directory reads `members` with, in one place so the
/// single-database and the routed directory cannot select different columns.
///
/// **`status` is the fourth column, and until 2026-09-28 it was not read.**
/// `definition-language.md` gives every member a `status` of `active` or
/// `suspended` and says *"suspension is a command, not a delete"*;
/// `AccessEngine::suspend` implements it; and this statement selected three
/// columns, so every member loaded as active and the engine's suspension had
/// no caller outside its own tests (`security-review-6.md` S6-002, verified
/// against the running binary). New columns go at the END: every reader
/// indexes by position.
///
/// **`principal` is the fifth column (E1, 2026-09-29).** The door resolves a
/// verified person and the tenant a request names to the member row whose
/// `principal` is that person, so one person is a different member in each
/// tenant. Before this the column was written and never read, and a token
/// for principal `usr_abc` was looked up among memberships keyed `mem_...`.
///
/// **`kind` is the sixth column.** A group is a `members` row with `kind:
/// group` (DL §3 Groups); it is a set of people, never a person who holds a
/// token, so the door skips it as a membership and reads its links from
/// `groupMembers` instead (`profile_ops::TenantAccess`).
pub const MEMBERS_SQL: &str = r#"SELECT "$space", "id", "role", "status", "principal", "kind" FROM "members" ORDER BY "$space", "id""#;
