//! The platform op names that the op tables and the features both read.
//! A leaf: it names no feature and no table, so a feature may name it
//! without reaching up into the tables that name every feature.

/// `std.space.callersOf($op: text)` — every principal currently able to call
/// `$op` in the bound space, with the *via* that gets them there.
pub const CALLERS_OF: &str = "std.space.callersOf";

/// `std.person.tenants`: the tenants the caller is a member of, with the
/// role held in each (owner ruling, 2026-09-29: *a person may see the list
/// of their own tenants*).
///
/// **A platform op scoped to the caller, not an auth route.** The door has
/// one pipeline (access check, catalog, metering, the single refusal) and a
/// route beside it would need its own copy of each, in `auth.rs` or
/// `serve.rs`. The op takes no parameter, so nothing can name another
/// person: the principal is the one the door proved. It runs in any tenant
/// the caller belongs to, and in the deployment's own space for any
/// signed-in person, seat or none (owner, 2026-12-08, ask 37). The answer
/// is about none of them in particular;
/// the tenant it ran in learns only that the person called an op, as it
/// learns of any call, and never the other tenants named in the answer.
/// Every role may call it and it asks for no presence: it is the person's
/// own information, and a password session may read it.
///
/// Another deployment calls it on behalf of a person when a grant names it
/// (`ordo_peer::consumer_grants::GRANTABLE_PLATFORM_OPS`), which holds the
/// one spelling of the name.
pub const MY_TENANTS: &str = ordo_peer::consumer_grants::PERSON_TENANTS;

/// Ops that answer about the caller and act on no space. The engine gives
/// them to every role and does not put them behind step-up.
pub fn person_scoped(name: &str) -> bool {
    name == MY_TENANTS
}
