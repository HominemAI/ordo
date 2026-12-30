//! What a program may declare and the host does not act on yet (board
//! `check-accepts-4-things-in-silence`). `ordo check` accepts each, because
//! the language reference says it is legal, and warns by name: what happens
//! today, and what to do instead. When the host starts to act on one, its
//! warning goes in the same change.

use ordo_schema::Field;
use ordo_syntax::{
    AuthDecl, FieldKind, GuardAtom, GuardClause, GuardExpr, Ident, Program, ScalarTy, Span,
};

/// The program has an `auth` block. The host reads sign-in from its settings.
pub const AUTH_NOT_ENFORCED: &str = "auth_not_enforced";
/// The blob door refuses the upload and the read
/// (`ordo_host::blob::PlatformBlobs`).
pub const BLOB_PRIVATE_NOT_SERVED: &str = "blob_private_not_served";
/// The blob door refuses the upload and the read.
pub const BLOB_SEALED_NOT_SERVED: &str = "blob_sealed_not_served";
/// The blob door refuses the upload, so there is never a file to read.
pub const BLOB_INLINE_NOT_SERVED: &str = "blob_inline_not_served";
/// A guard compares a field with something that is neither `$caller` nor a
/// literal (R-G3). The planner cannot render it, so every read, update and
/// delete under it fails. A warning, not a refusal, because a create can still
/// pass: one the guard exempts (G10a), or one another `or` branch admits.
pub const GUARD_NOT_COMPARABLE: &str = "guard_not_comparable";

/// One declaration the host does not act on.
pub struct NotServed {
    pub name: &'static str,
    pub span: Span,
    pub message: String,
}

pub fn not_served(program: &Program) -> Vec<NotServed> {
    let mut out = Vec::new();
    if let Some(a) = &program.auth {
        out.push(NotServed {
            name: AUTH_NOT_ENFORCED,
            span: a.span,
            message: format!(
                "the `auth` block is recorded and not yet enforced: sign-in follows the \
                 deployment's settings, whatever the block says. Set {} on the deployment",
                listed(&auth_settings(a))
            ),
        });
    }
    for e in &program.entities {
        for (verb, clause) in [("read", &e.access_read), ("write", &e.access_write)] {
            let Some(GuardClause::Walk(walk)) = clause else {
                continue;
            };
            let fails = if verb == "read" {
                "every read under this guard fails"
            } else {
                "every update and delete under this guard fails, and a create never counts \
                 the comparison as true"
            };
            let mut found = Vec::new();
            not_comparable(walk, &mut found);
            for (path, span) in found {
                let path: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();
                out.push(NotServed {
                    name: GUARD_NOT_COMPARABLE,
                    span,
                    message: format!(
                        "`access {verb}` on `{}` compares `{}` with another field or an \
                         expression, which no guard can do: {fails}. A guard compares with \
                         `$caller` or a literal only: take the comparison out",
                        e.name.name,
                        path.join(".")
                    ),
                });
            }
        }
        for f in &e.fields {
            if f.kind != FieldKind::Scalar(ScalarTy::Blob) {
                continue;
            }
            // One warning a field, in the order the door asks.
            let (name, word, why) = if f.private {
                (
                    BLOB_PRIVATE_NOT_SERVED,
                    "private",
                    "the host refuses its uploads and reads, because the path for a file \
                     the client encrypts is not built",
                )
            } else if f.inline {
                (
                    BLOB_INLINE_NOT_SERVED,
                    "inline",
                    "the host refuses its uploads, so the field stays empty",
                )
            } else if f.sealed {
                (
                    BLOB_SEALED_NOT_SERVED,
                    "sealed",
                    "the host refuses its uploads and reads",
                )
            } else {
                continue;
            };
            out.push(NotServed {
                name,
                span: f.span,
                message: format!(
                    "`{}.{}` is `blob {word}`, and {why}. Declare it `blob?`: Ordo encrypts \
                     those files before it stores them",
                    e.name.name, f.name.name
                ),
            });
        }
    }
    out
}

/// The comparisons in a walk whose right side is no literal the planner can
/// render, asked of the function that renders them.
fn not_comparable<'a>(g: &'a GuardExpr, out: &mut Vec<(&'a [Ident], Span)>) {
    for atom in g.disjuncts.iter().flatten() {
        match atom {
            GuardAtom::Cmp {
                path,
                lit: Some(lit),
                span,
                ..
            } if ordo_schema::ddl::literal(lit).is_err() => out.push((path, *span)),
            GuardAtom::Step { inner, .. } => not_comparable(inner, out),
            _ => {}
        }
    }
}

/// The settings (`docs/settings.md`) that decide today what the block's
/// clauses say, in the block's documented order. An empty block names the
/// one that turns sign-in on.
fn auth_settings(a: &AuthDecl) -> Vec<String> {
    // Every clause is named, so a new one does not compile until it is here.
    let AuthDecl {
        methods,
        providers,
        passkey_name,
        provisioning,
        self_serve,
        guest,
        linking,
        second_factor,
        user_verification,
        session,
        remember,
        span: _,
    } = a;
    let mut out: Vec<String> = Vec::new();
    let mut add = |written: bool, name: &str| {
        if written {
            out.push(name.to_string());
        }
    };
    add(methods.is_some(), "ORDO_AUTH_METHODS");
    for p in providers {
        let name = p.name.name.to_uppercase();
        add(true, &format!("ORDO_AUTH_{name}_*"));
    }
    add(passkey_name.is_some(), "ORDO_AUTH_RP_NAME");
    add(provisioning.is_some(), "ORDO_AUTH_PROVISIONING");
    add(self_serve.is_some(), "ORDO_PROVISION_SELF_SERVE");
    add(guest.is_some(), "ORDO_AUTH_GUEST");
    add(
        guest.as_ref().is_some_and(|g| g.keep.is_some()),
        "ORDO_AUTH_GUEST_TTL_SECS",
    );
    add(linking.is_some(), "ORDO_AUTH_LINKING");
    add(
        linking.as_ref().is_some_and(|l| l.window.is_some()),
        "ORDO_AUTH_LINKING_SECS",
    );
    add(second_factor.is_some(), "ORDO_AUTH_SECOND_FACTOR");
    add(user_verification.is_some(), "ORDO_AUTH_USER_VERIFICATION");
    add(session.is_some(), "ORDO_SESSION_SECS");
    add(
        session.as_ref().is_some_and(|s| s.max.is_some()),
        "ORDO_SESSION_MAX_SECS",
    );
    add(remember.is_some(), "ORDO_REMEMBER");
    add(
        remember.as_ref().is_some_and(|r| r.idle.is_some()),
        "ORDO_REMEMBER_SECS",
    );
    add(
        remember.as_ref().is_some_and(|r| r.max.is_some()),
        "ORDO_REMEMBER_MAX_SECS",
    );
    if out.is_empty() {
        out.push("ORDO_AUTH_METHODS".to_string());
    }
    out
}

/// `` `a`, `b` and `c` ``.
pub(crate) fn listed(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A `blob` field's type as the check summary prints it: with the storage
/// and custody words it was declared with.
pub fn blob_words(f: &Field) -> String {
    let mut s = "blob".to_string();
    for (on, word) in [
        (f.sealed, " sealed"),
        (f.private, " private"),
        (f.inline, " inline"),
    ] {
        if on {
            s.push_str(word);
        }
    }
    s
}
