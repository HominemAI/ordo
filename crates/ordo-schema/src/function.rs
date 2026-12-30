//! Backend functions, checked against the program
//! (`plan-backend-functions.md` §4.1, increment 1).
//!
//! A function is the app developer's own code. The program declares what it
//! may reach: the hosts in `egress`, the secrets in `secrets`, and its
//! limits. What is checked here is what the declaration alone can answer.
//! The code file itself is read, size-checked and hashed by `ordo apply`.
//!
//! | Class | Refused |
//! |---|---|
//! | `invalid_function` | a duplicate name, a name an op or routine has, a domain that is not the program's, an answer other than `json`, a caller other than `member`, a code path that is absolute, climbs out with `..` or is not `.js`/`.mjs`, a host that is not a DNS name, `*.example.com` or `*`, or is listed twice, a secret listed twice, a `uses` name that is not one of the program's ops or is listed twice, a limit outside the deployment's ceilings, a `trigger` that could never fire (as a routine's), `unguarded` on a page function |
//!
//! An op a triggered function lists is held to a routine's rules by
//! [`crate::routine::check_used_op`], which the registration gate runs
//! (`ordo_plan::cost::check_functions`): it needs the ops `acl` derives.
//!
//! **`uses`** (increment 4) names the ops `ctx.op` may call: the program's
//! own `op` declarations and the ops `acl` derives. A platform op
//! (`std.*`) cannot be named, so a function never writes membership or
//! tenant state. A function is not an op, so it cannot call another.

use ordo_syntax::decl::{FunctionDecl, Program};
use ordo_syntax::HostPattern;

use crate::{Schema, SchemaError};

/// The ceilings a function's `limit` may reach by default (§9). A
/// deployment owner can raise them (`ORDO_FN_WALL_CEILING_SECS`,
/// `ORDO_FN_CPU_CEILING_SECS`, `ORDO_FN_MEMORY_CEILING_BYTES`), so the
/// check takes them as a [`FnCeilings`]; this crate reads no setting.
pub const MAX_WALL_MS: u64 = 15 * 60 * 1000;
pub const MAX_CPU_MS: u64 = 60 * 1000;
pub const MAX_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// The most a deployment may set each ceiling to: a day of wall time and
/// CPU time, and 4 GiB, the most one instance of 32-bit WebAssembly
/// memory can hold.
pub const CAP_WALL_MS: u64 = 86_400 * 1000;
pub const CAP_CPU_MS: u64 = 86_400 * 1000;
pub const CAP_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// What a function's `limit` may reach. The default is today's ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FnCeilings {
    pub wall_ms: u64,
    pub cpu_ms: u64,
    pub memory_bytes: u64,
}

impl Default for FnCeilings {
    fn default() -> FnCeilings {
        FnCeilings {
            wall_ms: MAX_WALL_MS,
            cpu_ms: MAX_CPU_MS,
            memory_bytes: MAX_MEMORY_BYTES,
        }
    }
}

impl FnCeilings {
    /// The most any deployment's ceilings can be. `ordo check` has no
    /// deployment to ask, so it refuses only what no deployment could
    /// take; the deployment's own ceilings are checked at apply.
    pub fn caps() -> FnCeilings {
        FnCeilings {
            wall_ms: CAP_WALL_MS,
            cpu_ms: CAP_CPU_MS,
            memory_bytes: CAP_MEMORY_BYTES,
        }
    }
}

fn show_ms(ms: u64) -> String {
    if ms.is_multiple_of(60_000) {
        format!("{}m", ms / 60_000)
    } else if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

fn show_bytes(b: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if b.is_multiple_of(1024 * MB) {
        format!("{} gb", b / (1024 * MB))
    } else {
        format!("{} mb", b.div_ceil(MB))
    }
}
/// Below this the engine itself does not fit.
pub const MIN_MEMORY_BYTES: u64 = 8 * 1024 * 1024;

fn refuse(span: ordo_syntax::Span, message: String) -> SchemaError {
    SchemaError {
        code: "invalid_function",
        message,
        span,
    }
}

/// Check every function in `program`.
pub fn check(schema: &Schema, program: &Program) -> Result<(), SchemaError> {
    check_with(schema, program, &FnCeilings::default())
}

/// [`check`], with the ceilings a function's `limit` may reach.
pub fn check_with(
    schema: &Schema,
    program: &Program,
    ceilings: &FnCeilings,
) -> Result<(), SchemaError> {
    let mut seen: Vec<&str> = Vec::new();
    for f in &program.functions {
        let name = f.name.name.as_str();
        if seen.contains(&name) {
            return Err(refuse(
                f.name.span,
                format!("function `{name}` is declared twice"),
            ));
        }
        seen.push(name);
        if program.ops.iter().any(|o| o.name.name == name) {
            return Err(refuse(
                f.name.span,
                format!("`{name}` names both an op and a function; give the function its own name"),
            ));
        }
        if program.routines.iter().any(|r| r.name.name == name) {
            return Err(refuse(
                f.name.span,
                format!("`{name}` names both a routine and a function; give one its own name"),
            ));
        }
        if let (Some(d), Some(prog)) = (&f.domain, &schema.domain) {
            if &d.name != prog {
                return Err(refuse(
                    d.span,
                    format!(
                        "function `{name}` says `in {}`, and this program is domain `{prog}`",
                        d.name
                    ),
                ));
            }
        }
        check_call(f)?;
        check_trigger(schema, f)?;
        check_code(f)?;
        check_egress(f)?;
        check_secrets(schema, f)?;
        check_uses(schema, program, f)?;
        check_limits(f, ceilings)?;
    }
    Ok(())
}

fn check_call(f: &FunctionDecl) -> Result<(), SchemaError> {
    if f.returns.name != "json" {
        return Err(refuse(
            f.returns.span,
            format!(
                "function `{}` answers `{}`; a function answers `json` (a stream is a later \
                 increment)",
                f.name.name, f.returns.name
            ),
        ));
    }
    match f.by.name.as_str() {
        "member" => {}
        "public" => {
            return Err(refuse(
                f.by.span,
                format!(
                    "function `{}` is `by public`: a public function runs with the visitor's \
                     public grants and is not built yet; use `by member`",
                    f.name.name
                ),
            ))
        }
        other => {
            return Err(refuse(
                f.by.span,
                format!(
                    "function `{}` is `by {other}`; increment 1 builds `by member`: a signed-in \
                     member of the tenant",
                    f.name.name
                ),
            ))
        }
    }
    let mut params: Vec<&str> = Vec::new();
    for p in &f.params {
        if params.contains(&p.name.name.as_str()) {
            return Err(refuse(
                p.name.span,
                format!("`${}` is declared twice", p.name.name),
            ));
        }
        if p.list.is_some() {
            return Err(SchemaError {
                code: "invalid_each",
                message: format!(
                    "function `{}`: `${}` is a list, and a list parameter is a write op's. Take \
                     the elements as `${}: json`, or call an op that takes the list (`uses`)",
                    f.name.name, p.name.name, p.name.name
                ),
                span: p.name.span,
            });
        }
        params.push(&p.name.name);
    }
    Ok(())
}

/// **A triggered function** (increment 5): its clause is checked as a
/// routine's is, by the one check. `unguarded` lifts a change run's row
/// bound, so a function the page calls has nothing for it to lift.
fn check_trigger(schema: &Schema, f: &FunctionDecl) -> Result<(), SchemaError> {
    let what = format!("function `{}`", f.name.name);
    let Some((trigger, span)) = &f.trigger else {
        if f.unguarded {
            return Err(refuse(
                f.name.span,
                format!(
                    "{what} is `unguarded` and called from the page: it runs as the person \
                     calling, and no word lifts their guards. `unguarded` goes with `trigger \
                     when ...`, where it lifts the bound to the changed rows"
                ),
            ));
        }
        return Ok(());
    };
    crate::routine::check_trigger_clause(schema, "invalid_function", &what, trigger, *span)
}

/// Is every op `f` calls bounded to the rows of the change that woke it
/// (R-G20)? A schedule run's are not, nor an `unguarded` function's.
pub fn bounded(f: &FunctionDecl) -> bool {
    matches!(
        f.trigger,
        Some((ordo_syntax::RoutineTrigger::Change { .. }, _))
    ) && !f.unguarded
}

/// The code path is relative to the program's root and stays inside it.
fn check_code(f: &FunctionDecl) -> Result<(), SchemaError> {
    let path = f.code.as_str();
    let bad = |why: &str| {
        Err(refuse(
            f.code_span,
            format!("function `{}`: `code \"{path}\"` {why}", f.name.name),
        ))
    };
    if path.is_empty() {
        return bad("is empty");
    }
    if path.starts_with('/') || path.starts_with('\\') || path.contains(':') {
        return bad("must be relative to the program's directory");
    }
    if path.split(['/', '\\']).any(|s| s == "..") {
        return bad("must stay inside the program's directory (no `..`)");
    }
    if !(path.ends_with(".js") || path.ends_with(".mjs")) {
        return bad("must name a bundled JavaScript module, `.js` or `.mjs`");
    }
    Ok(())
}

/// Each `egress` entry is an exact DNS name, `*.example.com` (every name
/// under it, at any depth, never `example.com` itself) or `*` (any host),
/// owner 2026-12-24. Any other `*` is refused, naming the forms.
fn check_egress(f: &FunctionDecl) -> Result<(), SchemaError> {
    let mut seen: Vec<HostPattern> = Vec::new();
    for h in &f.egress {
        let pattern = match HostPattern::parse(&h.name) {
            Ok(HostPattern::Exact(e)) if !is_dns_name(&e) => None,
            Ok(p) => Some(p),
            Err(_) if h.name.contains('*') => {
                return Err(refuse(
                    h.span,
                    format!(
                        "`{}` is not an accepted wildcard: {}",
                        h.name,
                        ordo_syntax::host::ACCEPTED_FORMS
                    ),
                ))
            }
            Err(_) => None,
        };
        let Some(pattern) = pattern else {
            return Err(refuse(
                h.span,
                format!(
                    "`{}` is not a host name: write a DNS name such as `api.openai.com`, \
                     `*.example.com` or `*` (an address or a scheme is refused)",
                    h.name
                ),
            ));
        };
        if seen.contains(&pattern) {
            return Err(refuse(h.span, format!("`{}` is listed twice", h.name)));
        }
        seen.push(pattern);
    }
    Ok(())
}

/// Two or more labels of letters, digits and inner hyphens, and a last
/// label that is not all digits (so an IPv4 address is refused).
pub fn is_dns_name(h: &str) -> bool {
    let labels: Vec<&str> = h.split('.').collect();
    if labels.len() < 2 || h.len() > 253 {
        return false;
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    labels.iter().all(|l| label_ok(l))
        && !labels
            .last()
            .is_some_and(|l| l.chars().all(|c| c.is_ascii_digit()))
}

fn check_secrets(schema: &Schema, f: &FunctionDecl) -> Result<(), SchemaError> {
    let mut seen: Vec<&str> = Vec::new();
    for s in &f.secrets {
        if seen.contains(&s.name.as_str()) {
            return Err(refuse(
                s.span,
                format!("secret `{}` is listed twice", s.name),
            ));
        }
        seen.push(&s.name);
    }
    // A signing key (`secret hookKey`, no host) is used only as an HMAC key
    // in the host. A secret with hosts is sent, so it needs one of them.
    let sent = |name: &str| {
        schema
            .secrets
            .iter()
            .any(|d| d.name.name == name && !d.hosts.is_empty())
    };
    if f.egress.is_empty() && f.secrets.iter().any(|s| sent(&s.name)) {
        return Err(refuse(
            f.secrets
                .iter()
                .find(|s| sent(&s.name))
                .map_or(f.secrets[0].span, |s| s.span),
            format!(
                "function `{}` names secrets bound to hosts and no `egress` host: such a \
                 secret is only ever sent to a host, so list the hosts it calls",
                f.name.name
            ),
        ));
    }
    for s in &f.secrets {
        let Some(decl) = schema.secrets.iter().find(|d| d.name.name == s.name) else {
            return Err(refuse(
                s.span,
                format!(
                    "function `{}` uses secret `{}`, and the program declares no such secret: \
                     add `secret {} for <host>`, or `secret {}` for a signing key",
                    f.name.name, s.name, s.name, s.name
                ),
            ));
        };
        // A secret goes only to a host on both lists. Two lists no host
        // matches together could never send it: a mistake in one of them.
        // With wildcards, the lists agree when some host could match an
        // entry of each ([`HostPattern::overlaps`]): `*.example.com` and
        // `api.example.com` agree, `*.example.com` and `example.com` do not.
        let overlaps = || {
            f.egress.iter().any(|h| {
                let e = HostPattern::lenient(&h.name);
                decl.hosts
                    .iter()
                    .any(|s| HostPattern::lenient(s).overlaps(&e))
            })
        };
        if !decl.hosts.is_empty() && !overlaps() {
            let egress: Vec<&str> = f.egress.iter().map(|h| h.name.as_str()).collect();
            return Err(refuse(
                s.span,
                format!(
                    "function `{}` uses secret `{}`, which is bound to {}, and its egress is {}: \
                     no host it may call receives the secret",
                    f.name.name,
                    s.name,
                    decl.hosts.join(", "),
                    egress.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// Each name in `uses` is one of the program's ops, listed once.
fn check_uses(schema: &Schema, program: &Program, f: &FunctionDecl) -> Result<(), SchemaError> {
    let derived: Vec<String> = schema
        .entities
        .iter()
        .filter(|e| e.acl_levels.is_some())
        .flat_map(|e| crate::derived_op_names(&format!("{}Access", e.name)))
        .collect();
    let mut seen: Vec<&str> = Vec::new();
    for u in &f.uses {
        let name = u.name.as_str();
        if seen.contains(&name) {
            return Err(refuse(
                u.span,
                format!("op `{name}` is listed twice in `uses`"),
            ));
        }
        seen.push(name);
        let is_op =
            program.ops.iter().any(|o| o.name.name == name) || derived.iter().any(|d| d == name);
        if is_op {
            continue;
        }
        let what = if program.functions.iter().any(|g| g.name.name == name) {
            "is a function, and a function calls ops only"
        } else if program.routines.iter().any(|r| r.name.name == name) {
            "is a routine, and a function calls ops only"
        } else {
            "is not an op in this program"
        };
        return Err(refuse(
            u.span,
            format!(
                "function `{}` uses `{name}`, which {what}: name an `op` the program declares",
                f.name.name
            ),
        ));
    }
    Ok(())
}

/// One function's `limit` against `ceilings`: the check `ordo check` and a
/// deployment's apply share. A limit over a ceiling names the setting a
/// deployment owner raises.
pub fn check_limits(f: &FunctionDecl, ceilings: &FnCeilings) -> Result<(), SchemaError> {
    let Some(span) = f.limits.span else {
        return Ok(());
    };
    let over = |what: &str, max: String, setting: &str| {
        Err(refuse(
            span,
            format!(
                "function `{}`: the `{what}` limit is over the ceiling of {max}. A deployment \
                 owner raises the ceiling with {setting}",
                f.name.name
            ),
        ))
    };
    if let Some(ms) = f.limits.wall_ms {
        if ms == 0 {
            return Err(refuse(span, "a `wall` limit of 0 lets nothing run".into()));
        }
        if ms > ceilings.wall_ms {
            return over(
                "wall",
                show_ms(ceilings.wall_ms),
                "ORDO_FN_WALL_CEILING_SECS",
            );
        }
    }
    if let Some(ms) = f.limits.cpu_ms {
        if ms == 0 {
            return Err(refuse(span, "a `cpu` limit of 0 lets nothing run".into()));
        }
        if ms > ceilings.cpu_ms {
            return over("cpu", show_ms(ceilings.cpu_ms), "ORDO_FN_CPU_CEILING_SECS");
        }
    }
    if let Some(b) = f.limits.memory_bytes {
        if b > ceilings.memory_bytes {
            return over(
                "memory",
                show_bytes(ceilings.memory_bytes),
                "ORDO_FN_MEMORY_CEILING_BYTES",
            );
        }
        if b < MIN_MEMORY_BYTES {
            return Err(refuse(
                span,
                format!(
                    "function `{}`: a `memory` limit under 8 mb leaves no room for the engine",
                    f.name.name
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_dns_name;

    fn check(src: &str) -> Result<(), String> {
        let p = ordo_syntax::parse_program(src).map_err(|e| e.message)?;
        crate::build(&p).map(|_| ()).map_err(|e| e.message)
    }

    const OK: &str = "domain notes\nentity notes { title: text }\n\
        secret llmKey for api.example.com\n\
        function suggestTitle in notes {\n  call($text: text) -> json\n  code \"fn/s.js\"\n  \
        egress api.example.com\n  secrets llmKey\n  limit wall 30s, memory 64 mb\n}\n";

    fn check_with_ceilings(src: &str, c: &super::FnCeilings) -> Result<(), String> {
        let p = ordo_syntax::parse_program(src).map_err(|e| e.message)?;
        crate::build_with_ceilings(&p, &crate::KeyTable::default(), c)
            .map(|_| ())
            .map_err(|e| e.message)
    }

    /// Owner, 2026-12-24: the ceilings are a parameter, `Default` is the
    /// old constants, and a refusal prints the ceiling in force and names
    /// the setting that raises it.
    #[test]
    fn the_ceilings_are_a_parameter_and_a_refusal_names_the_setting() {
        use super::FnCeilings;
        let d = FnCeilings::default();
        assert_eq!(
            (d.wall_ms, d.cpu_ms, d.memory_bytes),
            (15 * 60_000, 60_000, 512 << 20)
        );
        for (from, to, setting, shown) in [
            (
                "limit wall 30s",
                "limit wall 20m",
                "ORDO_FN_WALL_CEILING_SECS",
                "15m",
            ),
            (
                "limit wall 30s",
                "limit wall 30s, cpu 2m",
                "ORDO_FN_CPU_CEILING_SECS",
                "1m",
            ),
            (
                "memory 64 mb",
                "memory 1024 mb",
                "ORDO_FN_MEMORY_CEILING_BYTES",
                "512 mb",
            ),
        ] {
            let src = OK.replace(from, to);
            let e = check_with_ceilings(&src, &d).unwrap_err();
            assert!(e.contains(setting) && e.contains(shown), "{e}");
            // The same program, with the ceiling raised.
            let raised = FnCeilings {
                wall_ms: 3_600_000,
                cpu_ms: 600_000,
                memory_bytes: 2 << 30,
            };
            check_with_ceilings(&src, &raised).unwrap();
        }
        // A raised ceiling prints as raised.
        let low = FnCeilings {
            wall_ms: 90_000,
            ..d
        };
        let e =
            check_with_ceilings(&OK.replace("limit wall 30s", "limit wall 2m"), &low).unwrap_err();
        assert!(e.contains("ceiling of 90s"), "{e}");
        // The sanity checks hold at any ceiling.
        let big = FnCeilings::caps();
        assert!(check_with_ceilings(&OK.replace("memory 64 mb", "memory 2 mb"), &big).is_err());
        assert!(check_with_ceilings(&OK.replace("limit wall 30s", "limit wall 0s"), &big).is_err());
        // `ordo check`'s ceilings are the caps: a day, a day, 4 GiB.
        assert_eq!(
            (big.wall_ms, big.cpu_ms, big.memory_bytes),
            (86_400_000, 86_400_000, 4 << 30)
        );
        // The default build refuses what a deployment ceiling would allow.
        assert!(check(&OK.replace("limit wall 30s", "limit wall 20m")).is_err());
    }

    #[test]
    fn a_well_formed_function_is_accepted() {
        check(OK).unwrap();
    }

    /// Owner, 2026-12-24: wildcards on `egress` and on a secret's hosts.
    /// The two lists agree when some host could match both.
    #[test]
    fn wildcards_are_accepted_and_the_secret_lists_must_overlap() {
        let with = |secret: &str, egress: &str| {
            OK.replace("secret llmKey for api.example.com", secret)
                .replace("egress api.example.com", egress)
        };
        for (secret, egress) in [
            ("secret llmKey for *.example.com", "egress api.example.com"),
            ("secret llmKey for api.example.com", "egress *.example.com"),
            ("secret llmKey for *", "egress api.example.com"),
            ("secret llmKey for api.example.com", "egress *"),
            ("secret llmKey for *.eu.example.com", "egress *.example.com"),
            ("secret llmKey for *", "egress *"),
        ] {
            check(&with(secret, egress)).unwrap_or_else(|e| panic!("{secret} / {egress}: {e}"));
        }
        for (secret, egress) in [
            ("secret llmKey for example.com", "egress *.example.com"),
            ("secret llmKey for *.example.net", "egress *.example.com"),
            (
                "secret llmKey for *.a.example.com",
                "egress *.b.example.com",
            ),
        ] {
            let e = check(&with(secret, egress)).expect_err(secret);
            assert!(e.contains("no host it may call receives the secret"), "{e}");
        }
        for bad in [
            "egress \"api.*.com\"",
            "egress \"*example.com\"",
            "egress \"*.10.0.0.1\"",
        ] {
            let e = check(&with("secret llmKey for *", bad)).expect_err(bad);
            assert!(
                e.contains("`*.example.com`") && e.contains("`*`"),
                "{bad}: {e}"
            );
        }
        let e = check(&with("secret llmKey for *", "egress *, *")).expect_err("twice");
        assert!(e.contains("listed twice"), "{e}");
    }

    #[test]
    fn a_signing_key_needs_no_egress() {
        let src = "domain notes\nentity notes { title: text }\n\
            secret hookKey\n\
            function checkHook in notes {\n  call($body: text) -> json\n  code \"fn/h.js\"\n  \
            secrets hookKey\n}\n";
        check(src).unwrap();
    }

    /// Increment 2: a function takes a file as a `blob` parameter. An op
    /// still may not (`ordo-sema`, `check_content_params`: `blob_parameter`).
    /// The function reads it as the caller, so a handle grants nothing the
    /// caller could not read already.
    #[test]
    fn a_function_takes_a_blob_parameter() {
        let src = OK.replace("call($text: text)", "call($file: blob, $hint: text)");
        check(&src).unwrap();
    }

    /// Increment 4: `uses` names the program's ops, and the ops `acl`
    /// derives.
    #[test]
    fn a_function_uses_the_programs_ops() {
        let src =
            OK.replace(
                "entity notes { title: text }",
                "entity notes { title: text\n acl (read, write) }",
            )
            .replace(
                "  secrets llmKey\n",
                "  secrets llmKey\n  uses allNotes, grantNotesAccess\n",
            ) + "op allNotes = notes[title]\n";
        check(&src).unwrap();
    }

    /// Increment 5: a triggered function's clause is checked as a
    /// routine's, `uses` may be listed, and `unguarded` needs a trigger.
    #[test]
    fn a_triggered_function_checks_its_trigger_as_a_routine_does() {
        let every = OK.replace("call($text: text) -> json", "trigger every day 07:00Z");
        check(&every).unwrap();
        let when = OK.replace(
            "call($text: text) -> json",
            "trigger when notes.notes.created",
        );
        check(&when).unwrap();
        for (src, why) in [
            (
                OK.replace(
                    "call($text: text) -> json",
                    "trigger when other.notes.created",
                ),
                "this program is domain `notes`, so it would never fire",
            ),
            (
                OK.replace(
                    "call($text: text) -> json",
                    "trigger when notes.nothing.created",
                ),
                "which this program does not declare",
            ),
            (
                OK.replace("call($text: text) -> json", "trigger when notes.*.created"),
                "A wildcard entity is not built yet",
            ),
        ] {
            let e = check(&src).expect_err(&src);
            assert!(
                e.contains("function `suggestTitle`") && e.contains(why),
                "{e}"
            );
        }
        let src = every.replace("  secrets llmKey\n", "  secrets llmKey\n  uses allNotes\n")
            + "op allNotes = notes[title]\n";
        check(&src).unwrap();
        check(&when.replace("  secrets llmKey\n", "  secrets llmKey\n  unguarded\n")).unwrap();
        let e = check(&OK.replace("  secrets llmKey\n", "  secrets llmKey\n  unguarded\n"))
            .unwrap_err();
        assert!(
            e.contains("called from the page") && e.contains("`trigger when ...`"),
            "{e}"
        );
    }

    #[test]
    fn each_refusal_names_its_reason() {
        let cases = [
            (
                OK.replace("Title in notes", "Title in other"),
                "this program is domain",
            ),
            (OK.replace("-> json", "-> text"), "answers `json`"),
            (OK.replace("-> json", "-> json by public"), "not built yet"),
            (OK.replace("fn/s.js", "../s.js"), "no `..`"),
            (OK.replace("fn/s.js", "/abs/s.js"), "relative"),
            (OK.replace("fn/s.js", "fn/s.ts"), "`.js` or `.mjs`"),
            (
                OK.replace(
                    "egress api.example.com",
                    "egress api.example.com, api.example.com",
                ),
                "listed twice",
            ),
            (
                OK.replace("egress api.example.com", "egress \"10.0.0.1\""),
                "not a host name",
            ),
            (OK.replace("limit wall 30s", "limit wall 20m"), "ceiling"),
            (
                OK.replace("secrets llmKey", "secrets otherKey"),
                "declares no such secret",
            ),
            (
                OK.replace("egress api.example.com", "egress api.elsewhere.com"),
                "no host it may call receives the secret",
            ),
            (OK.replace("memory 64 mb", "memory 2 mb"), "under 8 mb"),
            (
                OK.replace("  secrets llmKey\n", "  secrets llmKey\n  uses noSuchOp\n"),
                "`noSuchOp`, which is not an op in this program",
            ),
            (
                OK.replace(
                    "  secrets llmKey\n",
                    "  secrets llmKey\n  uses suggestTitle\n",
                ),
                "is a function",
            ),
            (
                format!(
                    "{}op allNotes = notes[title]\n",
                    OK.replace(
                        "  secrets llmKey\n",
                        "  secrets llmKey\n  uses allNotes, allNotes\n"
                    )
                ),
                "listed twice in `uses`",
            ),
            (OK.replace("  egress api.example.com\n", ""), "no `egress`"),
            (
                format!("{OK}op suggestTitle = notes[title]\n"),
                "both an op and a function",
            ),
        ];
        for (src, want) in cases {
            let e = check(&src).expect_err(&src);
            assert!(e.contains(want), "{want:?} not in {e:?}\n{src}");
        }
    }

    #[test]
    fn host_names() {
        assert!(is_dns_name("api.openai.com"));
        assert!(is_dns_name("my-model.example.com"));
        assert!(!is_dns_name("localhost"));
        assert!(!is_dns_name("1.2.3.4"));
        assert!(!is_dns_name("-x.example.com"));
        assert!(!is_dns_name("a..b"));
    }
}
