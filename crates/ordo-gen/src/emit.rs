//! **The AST → builder-call emitter**, and with it the isomorphism proof.
//!
//! # Why this is honest
//!
//! Track C's bar is that "isomorphism is a conformance-tested property, not an
//! aspiration": builder output ≡ hand-written `.ordo`, **both directions**. A
//! hand-written set of builder programs would test the direction that is easy
//! and prove nothing about the other — it would only ever exercise the nodes
//! whoever wrote it thought of.
//!
//! This module machine-translates a *parsed* program into the builder calls
//! that reconstruct it, matching **exhaustively** on every AST enum. So:
//!
//! - a node kind with no builder spelling **fails `cargo build`** (no arm), or
//!   fails loudly by name (an arm that returns `Err`), and the corpus report
//!   lists it as a miss rather than skipping it;
//! - a node kind that *is* reachable in the corpus is emitted, run through
//!   `synth`, reparsed, and compared against the original tree — so the
//!   builder's spelling of it is checked against the parser's, not against
//!   somebody's memory of the grammar.
//!
//! The other direction — everything the builder can express parses — is the
//! same test read backwards: every method the generator emits ends up in the
//! synthesized text of some corpus program, and that text is parsed.
//!
//! # What it is not
//!
//! Not a decompiler. It starts from an AST this repository's own parser
//! produced, so it never has to guess; `ordo-decompile` is the crate that
//! guesses, and it guesses from SQL.

use std::collections::BTreeMap;

use ordo_syntax::decl::{
    AggDecl, CheckDecl, EntityDecl, ExternalDecl, FieldDecl, FieldKind, FunctionDecl, GuardAtom,
    GuardClause, GuardExpr, LetDecl, MatchKind, OpBody, OpDecl, ParamDecl, Pipeline, ProjItem,
    ReassignTarget, ReleaseDecl, ReleaseEffect, ReleaseMode, RoutineDecl, RoutineTrigger, ScalarTy,
    Source, SourceArg, Step, TakeCount, WriteStmt,
};
use ordo_syntax::{AggShape, CondArm, Condition, Expr, Program};
use ordo_syntax::{AGGREGATE_SHAPES, ALLOCATE_MODES};

use crate::spell;
use crate::ts;

/// Everything the emitter may need to import, in the order the barrel exports
/// it. Only the names that appear in the emitted body are imported, because
/// the package compiles under `noUnusedLocals`.
const IMPORTABLE: &[&str] = &[
    "agg",
    "and",
    "as_",
    FUNCTION_BUILDER,
    "bare",
    "cond",
    "daily",
    "dateLit",
    "datetimeLit",
    "decLit",
    "desc",
    "asc",
    "auth",
    "domain",
    "durationLit",
    "each",
    "entity",
    "every",
    "external",
    "peer",
    "grant",
    "grantProvider",
    "f",
    "fn",
    "g",
    "key",
    "lit",
    "minus",
    "named",
    "not",
    "nul",
    "op",
    "or",
    "param",
    "path",
    "rel",
    "release",
    "routine",
    "secret",
    "src",
    "star",
    "synth",
    "t",
    "when",
];

/// The CDK's builder for a `function` block. `fn` is the expression-function
/// namespace, so it is `backendFunction` until the owner names it; this and
/// `clients/ordo-cdk/src/core/function.ts` are the places that spell it.
const FUNCTION_BUILDER: &str = "backendFunction";

/// Emit a TypeScript module that rebuilds `program` through the builder.
///
/// `import_from` is the module specifier the fixture imports the package
/// under — a relative path inside the package's own tests, the package name
/// outside it.
pub fn emit_program(program: &Program, import_from: &str) -> Result<String, String> {
    let mut e = Emitter::default();
    let mut body = String::new();
    let mut synth_args: Vec<String> = Vec::new();
    let mut needs_external = false;
    let mut needs_key = false;
    let needs_peer = !program.peers.is_empty();
    let needs_grant = program.grants.iter().any(|g| !g.provider);
    let needs_grant_provider = program.grants.iter().any(|g| g.provider);
    let needs_secret = !program.secrets.is_empty();
    let needs_function = !program.functions.is_empty();

    if let Some(d) = &program.domain {
        synth_args.push(match &d.version {
            Some(v) => format!("domain({}, {})", ts::str_lit(&d.name.name), ts::str_lit(v)),
            None => format!("domain({})", ts::str_lit(&d.name.name)),
        });
    }
    if let Some(a) = &program.auth {
        synth_args.push(auth_call(a));
    }
    // Peers print before the externals that read them, as `synth` requires.
    for p in &program.peers {
        let bind = e.bind(&p.name.name);
        // A block lists the granter's ops this deployment calls (step G4).
        let uses = p
            .uses
            .iter()
            .map(|u| ts::str_lit(&u.op))
            .collect::<Vec<_>>()
            .join(", ");
        body.push_str(&format!(
            "const {bind} = peer({}, [{uses}]);\n\n",
            ts::str_lit(&p.name.name)
        ));
        e.peers.insert(p.name.name.clone(), bind.clone());
        synth_args.push(bind);
    }
    // A grant's lines are strings, as written; what they match is the
    // apply's question.
    for g in &program.grants {
        let lines = g
            .lines
            .iter()
            .map(|l| ts::str_lit(&l.text()))
            .collect::<Vec<_>>()
            .join(", ");
        let name = ts::str_lit(&g.name.name);
        synth_args.push(if g.provider {
            format!("grantProvider({name}, [{lines}])")
        } else if g.as_itself {
            format!("grant({name}, [{lines}], {{ asItself: true }})")
        } else {
            format!("grant({name}, [{lines}])")
        });
    }
    for ent in &program.entities {
        let bind = e.bind(&ent.name.name);
        body.push_str(&format!("const {bind} = {};\n\n", e.entity(ent)?));
        synth_args.push(bind);
    }
    for ext in &program.externals {
        // `external(...)` and its `key.<ty>(...)` line are written by `Emitter::external`.
        needs_external = true;
        needs_key = true;
        let bind = e.bind(&ext.name.name);
        body.push_str(&format!("const {bind} = {};\n\n", e.external(ext)?));
        synth_args.push(bind);
    }
    for op in &program.ops {
        let bind = e.bind(&op.name.name);
        body.push_str(&format!("const {bind} = {};\n\n", e.op(op)?));
        synth_args.push(bind);
    }
    for r in &program.routines {
        let bind = e.bind(&r.name.name);
        body.push_str(&format!("const {bind} = {};\n\n", e.routine(r)?));
        synth_args.push(bind);
    }
    if let Some(r) = &program.release {
        synth_args.push(e.release(r)?);
    }
    // `secret name for host, …`, or the bare signing key `secret name`.
    for sd in &program.secrets {
        let name = ts::str_lit(&sd.name.name);
        synth_args.push(if sd.hosts.is_empty() {
            format!("secret({name})")
        } else {
            let hosts: Vec<String> = sd.hosts.iter().map(|h| ts::str_lit(h)).collect();
            format!("secret({name}, [{}])", hosts.join(", "))
        });
    }
    for f in &program.functions {
        let bind = e.bind(&f.name.name);
        body.push_str(&format!("const {bind} = {};\n\n", e.function(f)?));
        synth_args.push(bind);
    }

    let used: Vec<&str> = IMPORTABLE
        .iter()
        .copied()
        .filter(|n| {
            // `key`, `external` and `peer` are also option and field words, so a
            // whole-word mention would import them for nothing, and the
            // package compiles under `noUnusedLocals`. Their uses are calls.
            let mentioned = mentions(&code_only(&body), n)
                || synth_args.iter().any(|a| mentions(&code_only(a), n));
            if *n == "key" {
                needs_key
            } else if *n == "external" {
                needs_external
            } else if *n == "peer" {
                needs_peer
            } else if *n == "grant" {
                needs_grant
            } else if *n == "grantProvider" {
                needs_grant_provider
            } else if *n == "secret" {
                needs_secret
            } else if *n == FUNCTION_BUILDER {
                needs_function
            } else {
                mentioned
            }
        })
        .chain(std::iter::once("synth"))
        .collect();
    let mut imports: Vec<&str> = used;
    imports.sort_unstable();
    imports.dedup();

    Ok(format!(
        "{}import {{ {} }} from {};\n\n{body}export const ordo: string = synth(\n{}\n);\n",
        ts::header(
            "One corpus program, rebuilt through the builder.",
            "the program's own parsed AST, translated by `ordo_gen::emit`",
        ),
        imports.join(", "),
        ts::str_lit(import_from),
        synth_args
            .iter()
            .map(|a| format!("  {a},"))
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

/// A `wall` or `cpu` limit in the largest unit that holds it exactly, so
/// `30s` comes back as `30s` and `1500ms` as `1500ms`.
fn limit_duration(ms: u64) -> String {
    if ms > 0 && ms.is_multiple_of(3_600_000) {
        format!("{}h", ms / 3_600_000)
    } else if ms > 0 && ms.is_multiple_of(60_000) {
        format!("{}m", ms / 60_000)
    } else if ms > 0 && ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000)
    } else {
        format!("{ms}ms")
    }
}

/// A `memory` limit as `<n> kb|mb|gb`, the largest unit that holds it.
fn limit_size(function: &str, bytes: u64) -> Result<String, String> {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    Ok(if bytes.is_multiple_of(GB) {
        format!("{} gb", bytes / GB)
    } else if bytes.is_multiple_of(MB) {
        format!("{} mb", bytes / MB)
    } else if bytes.is_multiple_of(KB) {
        format!("{} kb", bytes / KB)
    } else {
        return Err(format!(
            "function `{function}`: a memory limit of {bytes} bytes is not a whole number of kb"
        ));
    })
}

/// `auth({ … })`: one key per clause written, in `AUTH_CLAUSES` order.
/// A clause not written is left out, so the compiler fills its default on
/// both sides of the round trip.
fn auth_call(a: &ordo_syntax::AuthDecl) -> String {
    use ordo_syntax::{ProviderSource, Provisioning, RememberMax};
    let s = |t: &str| ts::str_lit(t);
    let d = |x: &ordo_syntax::AuthDuration| ts::str_lit(&x.spelled());
    let mut keys: Vec<String> = Vec::new();
    if let Some(m) = &a.methods {
        let names: Vec<String> = m.names.iter().map(|n| s(&n.name)).collect();
        keys.push(format!("methods: [{}]", names.join(", ")));
    }
    if !a.providers.is_empty() {
        let ps: Vec<String> = a
            .providers
            .iter()
            .map(|p| {
                let how = match &p.source {
                    ProviderSource::Preset(i) => format!("preset: {}", s(&i.name)),
                    ProviderSource::Kind(k) => format!("kind: {}", s(k.as_str())),
                };
                let label = p
                    .label
                    .as_ref()
                    .map(|l| format!(", label: {}", s(l)))
                    .unwrap_or_default();
                format!("{}: {{ {how}{label} }}", p.name.name)
            })
            .collect();
        keys.push(format!("providers: {{ {} }}", ps.join(", ")));
    }
    if let Some(t) = &a.passkey_name {
        keys.push(format!("passkeyName: {}", s(&t.text)));
    }
    if let Some(p) = &a.provisioning {
        keys.push(match &p.mode {
            Provisioning::Domains(ds) => format!(
                "provisioning: {{ domains: [{}] }}",
                ds.iter().map(|h| s(&h.name)).collect::<Vec<_>>().join(", ")
            ),
            other => format!("provisioning: {}", s(other.mode())),
        });
    }
    if let Some(x) = &a.self_serve {
        keys.push(format!("selfServe: {}", x.on));
    }
    if let Some(g) = &a.guest {
        let keep = g
            .keep
            .as_ref()
            .map(|k| format!(", keep: {}", d(k)))
            .unwrap_or_default();
        keys.push(format!("guest: {{ on: {}{keep} }}", g.on));
    }
    if let Some(l) = &a.linking {
        let window = l
            .window
            .as_ref()
            .map(|w| format!(", window: {}", d(w)))
            .unwrap_or_default();
        keys.push(format!("linking: {{ on: {}{window} }}", l.on));
    }
    if let Some(x) = &a.second_factor {
        keys.push(format!("secondFactor: {}", s(x.level.as_str())));
    }
    if let Some(x) = &a.user_verification {
        keys.push(format!("userVerification: {}", s(x.level.as_str())));
    }
    if let Some(x) = &a.session {
        let mut v = format!("token: {}", d(&x.token));
        if let Some(m) = &x.max {
            v.push_str(&format!(", max: {}", d(m)));
        }
        if let Some(t) = &x.tenants {
            v.push_str(&format!(", tenants: [{}, {}]", d(&t.min), d(&t.max)));
        }
        keys.push(format!("session: {{ {v} }}"));
    }
    if let Some(r) = &a.remember {
        let mut v = format!("on: {}", r.on);
        if let Some(i) = &r.idle {
            v.push_str(&format!(", idle: {}", d(i)));
        }
        match &r.max {
            None => {}
            Some(RememberMax::Unbounded { .. }) => v.push_str(", max: 'none'"),
            Some(RememberMax::After(m)) => v.push_str(&format!(", max: {}", d(m))),
        }
        keys.push(format!("remember: {{ {v} }}"));
    }
    if keys.is_empty() {
        return "auth({})".to_string();
    }
    format!(
        "auth({{\n{}\n  }})",
        keys.iter()
            .map(|k| format!("    {k},"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// Whole-word mention, so `not` does not match inside `notes`.
/// `src` with the inside of every `'…'` literal blanked, so a word in a
/// string (`code: 'fn/x.js'`) is never read as a use of an import.
fn code_only(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut in_str = false;
    let mut escaped = false;
    for c in src.chars() {
        if in_str {
            if escaped {
                escaped = false;
                out.push(' ');
            } else if c == '\\' {
                escaped = true;
                out.push(' ');
            } else if c == '\'' {
                in_str = false;
                out.push(c);
            } else {
                out.push(' ');
            }
        } else {
            if c == '\'' {
                in_str = true;
            }
            out.push(c);
        }
    }
    out
}

fn mentions(hay: &str, needle: &str) -> bool {
    let bytes = hay.as_bytes();
    let n = needle.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
    let mut i = 0;
    while let Some(pos) = hay[i..].find(needle) {
        let start = i + pos;
        let end = start + n.len();
        // A name after `.` is a method (`release.member.when(`), never an import.
        let before_ok = start == 0 || (!word(bytes[start - 1]) && bytes[start - 1] != b'.');
        let after_ok = end == bytes.len() || !word(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        i = start + 1;
        if i >= hay.len() {
            break;
        }
    }
    false
}

#[derive(Default)]
struct Emitter {
    used: BTreeMap<String, usize>,
    /// Each `peer` line's nickname and the binding its `peer(...)` call got,
    /// so an external `from journal.notes` passes `{ peer: journal }`.
    peers: BTreeMap<String, String>,
    /// The parameters the op currently being emitted declares.
    ///
    /// `$caller` is the reason this field exists. It is an `Expr::Param` like
    /// any other, and no op declares it: it is the ambient principal, which
    /// `guards-conformance.md` treats as a parameter the door binds. So `p.`
    /// — the typed namespace built from the op's own list — cannot reach it,
    /// and the emitter spells any undeclared parameter `param('name')`
    /// instead. Getting this wrong produced `p.caller`, which is a TypeScript
    /// error rather than a silent one; it is written down here because the
    /// NEXT ambient parameter will look exactly as surprising.
    declared: std::collections::BTreeSet<String>,
}

impl Emitter {
    fn bind(&mut self, name: &str) -> String {
        let base = ts::binding(name);
        let n = self.used.entry(base.clone()).or_insert(0);
        *n += 1;
        if *n == 1 {
            base
        } else {
            format!("{base}_{n}")
        }
    }

    // ── shapes ───────────────────────────────────────────────────────────

    fn entity(&self, e: &EntityDecl) -> Result<String, String> {
        let fields: Vec<String> = e
            .fields
            .iter()
            .map(|f| self.field(f))
            .collect::<Result<_, _>>()?;
        let opts = match &e.key {
            Some(k) => format!(", {{ key: {} }}", ts::str_lit(&k.name)),
            None => String::new(),
        };
        let mut s = format!(
            "entity({}, {{\n{}\n}}{opts})",
            ts::str_lit(&e.name.name),
            fields
                .iter()
                .map(|f| format!("  {f},"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        for u in &e.unique_keys {
            s.push_str(&format!(
                "\n  .unique({})",
                u.iter()
                    .map(|i| ts::str_lit(&i.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for i in &e.indexes {
            s.push_str(&format!(
                "\n  .index({})",
                i.iter()
                    .map(|x| ts::str_lit(&x.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for c in &e.checks {
            let CheckDecl { cond, .. } = c;
            s.push_str(&format!("\n  .check({})", self.cond(cond)?));
        }
        if let Some(levels) = &e.acl {
            s.push_str(&format!(
                "\n  .acl({})",
                levels
                    .iter()
                    .map(|l| ts::str_lit(&l.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(mark) = &e.public {
            s.push_str(if mark.cascade {
                "\n  .publicAll()"
            } else {
                "\n  .public()"
            });
        }
        if let Some(gr) = &e.access_read {
            s.push_str(&format!("\n  .accessRead({})", self.guard_clause(gr)?));
        }
        if let Some(gw) = &e.access_write {
            s.push_str(&format!("\n  .accessWrite({})", self.guard_clause(gw)?));
        }
        Ok(s)
    }

    /// An `external`: the key line, then each mapped field with its
    /// `.column()`, then `.public()` and `.accessRead()` as `entity` does.
    fn external(&self, x: &ExternalDecl) -> Result<String, String> {
        let mut lines = vec![format!(
            "  id: key.{}({}),",
            x.key_ty.as_str(),
            ts::str_lit(&x.key_column.name)
        )];
        for f in &x.fields {
            let mut s = match &f.kind {
                FieldKind::Ref { target, .. } => format!("t.ref({})", ts::str_lit(&target.name)),
                FieldKind::Scalar(ty) => self.scalar_ctor(*ty)?,
            };
            if f.optional {
                s.push_str(".optional()");
            }
            if f.public {
                s.push_str(".public()");
            }
            s.push_str(&format!(".column({})", ts::str_lit(&f.column.name)));
            lines.push(format!("  {}: {s},", ts::key(&f.name.name)));
        }
        let mut opts = match self.peers.get(&x.schema.name) {
            Some(bind) => format!("peer: {bind}, table: {}", ts::str_lit(&x.table.name)),
            None => format!(
                "schema: {}, table: {}",
                ts::str_lit(&x.schema.name),
                ts::str_lit(&x.table.name)
            ),
        };
        if let Some(k) = &x.key {
            opts.push_str(&format!(", key: {}", ts::str_lit(&k.name)));
        }
        opts.push_str(", shared: true");
        let mut s = format!(
            "external({}, {{\n{}\n}}, {{ {opts} }})",
            ts::str_lit(&x.name.name),
            lines.join("\n"),
        );
        if x.public.is_some() {
            s.push_str("\n  .public()");
        }
        if let Some(gr) = &x.access_read {
            s.push_str(&format!("\n  .accessRead({})", self.guard_clause(gr)?));
        }
        Ok(s)
    }

    fn field(&self, f: &FieldDecl) -> Result<String, String> {
        let mut s = match &f.kind {
            // The target is always the string spelling, never the binding of
            // an already-declared entity: a tree self-edge references the
            // entity being declared, so a binding would be a use-before-init
            // in half the schemas that have one.
            FieldKind::Ref { target, .. } => format!("t.ref({})", ts::str_lit(&target.name)),
            FieldKind::Scalar(ty) => self.typed(*ty, f.text_max)?,
        };
        if f.optional {
            s.push_str(".optional()");
        }
        if let FieldKind::Ref { owned, tree, .. } = &f.kind {
            if *owned {
                s.push_str(".owned()");
            }
            if *tree {
                s.push_str(".tree()");
            }
        }
        if f.unique {
            s.push_str(".unique()");
        }
        if f.sealed {
            s.push_str(".sealed()");
        }
        if f.indexed {
            s.push_str(".indexed()");
        }
        if f.public {
            s.push_str(".public()");
        }
        if f.refinable {
            s.push_str(".refinable()");
        }
        if f.inline {
            s.push_str(".inline()");
        }
        if f.private {
            s.push_str(".private()");
        }
        if let Some(n) = &f.normalize {
            s.push_str(&format!(".normalize({})", ts::str_lit(&n.name)));
        }
        if let Some(d) = &f.default {
            s.push_str(&format!(".default({})", self.expr(d)?));
        }
        Ok(format!("{}: {s}", ts::key(&f.name.name)))
    }

    /// [`Self::scalar_ctor`], with a `text(64)` bound as `t.text(64)`.
    fn typed(&self, ty: ScalarTy, text_max: Option<u32>) -> Result<String, String> {
        match (ty, text_max) {
            (_, None) => self.scalar_ctor(ty),
            (ScalarTy::Text, Some(n)) => Ok(format!("t.text({n})")),
            (other, Some(_)) => Err(format!(
                "a length bound on `{}`: only `text` takes one",
                other.as_str()
            )),
        }
    }

    /// `backendFunction('name', { … })`: one key per clause written, in the
    /// parser's clause order. It answers `json` and is called `by member`,
    /// the only forms the CDK builds; any other is refused by name.
    fn function(&mut self, f: &FunctionDecl) -> Result<String, String> {
        let name = &f.name.name;
        if f.returns.name != "json" {
            return Err(format!(
                "function `{name}` answers `{}`; the CDK builds `-> json`",
                f.returns.name
            ));
        }
        if f.by.name != "member" {
            return Err(format!(
                "function `{name}` is `by {}`; the CDK builds `by member`",
                f.by.name
            ));
        }
        // No `p.` namespace is in scope: a default naming a parameter is
        // spelled `param('x')`.
        self.declared.clear();
        let mut keys: Vec<String> = Vec::new();
        if let Some(d) = &f.domain {
            keys.push(format!("in: {}", ts::str_lit(&d.name)));
        }
        let params: Vec<String> = f
            .params
            .iter()
            .map(|p| self.param(p))
            .collect::<Result<_, _>>()?;
        keys.push(if params.is_empty() {
            "call: {}".to_string()
        } else {
            format!("call: {{ {} }}", params.join(", "))
        });
        keys.push(format!("code: {}", ts::str_lit(&f.code)));
        let list = |items: Vec<&str>| {
            items
                .iter()
                .map(|i| ts::str_lit(i))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !f.egress.is_empty() {
            let hosts = f.egress.iter().map(|h| h.name.as_str()).collect();
            keys.push(format!("egress: [{}]", list(hosts)));
        }
        if !f.secrets.is_empty() {
            let names = f.secrets.iter().map(|s| s.name.as_str()).collect();
            keys.push(format!("secrets: [{}]", list(names)));
        }
        if !f.uses.is_empty() {
            let names = f.uses.iter().map(|s| s.name.as_str()).collect();
            keys.push(format!("uses: [{}]", list(names)));
        }
        let mut limits: Vec<String> = Vec::new();
        if let Some(ms) = f.limits.wall_ms {
            limits.push(format!("wall: {}", ts::str_lit(&limit_duration(ms))));
        }
        if let Some(ms) = f.limits.cpu_ms {
            limits.push(format!("cpu: {}", ts::str_lit(&limit_duration(ms))));
        }
        if let Some(b) = f.limits.memory_bytes {
            limits.push(format!("memory: {}", ts::str_lit(&limit_size(name, b)?)));
        }
        if !limits.is_empty() {
            keys.push(format!("limit: {{ {} }}", limits.join(", ")));
        }
        if f.nopause {
            keys.push("nopause: true".to_string());
        }
        Ok(format!(
            "{FUNCTION_BUILDER}({}, {{\n  {},\n}})",
            ts::str_lit(name),
            keys.join(",\n  ")
        ))
    }

    /// `t.text()`, `t.duration('ms')` — and a loud refusal for the one type
    /// that has no declaration form.
    fn scalar_ctor(&self, ty: ScalarTy) -> Result<String, String> {
        let sc = spell::scalar(ty);
        let Some(ctor) = sc.ctor else {
            return Err(format!(
                "`{}` has no declaration form (DL §2 marks it expression-only), so \
                 the builder has no constructor for it",
                ty.as_str()
            ));
        };
        Ok(match ty {
            ScalarTy::Duration(u) => {
                format!("t.{ctor}({})", ts::str_lit(spell::duration_unit(u)))
            }
            // `money(2)`: the places are part of the type (27ak). Bare
            // `money` is `money(0)` and is spelled bare, as the source
            // spells it.
            ScalarTy::Money(0) => format!("t.{ctor}()"),
            ScalarTy::Money(p) | ScalarTy::Decimal(p) => format!("t.{ctor}({p})"),
            ScalarTy::Text
            | ScalarTy::Int
            | ScalarTy::Bool
            | ScalarTy::Date
            | ScalarTy::Datetime
            | ScalarTy::Id
            // `blob` takes no constructor argument. `inline` is a
            // *modifier* — `t.blob().inline()` — because DL §2 says the
            // custody tiers and `inline` compose orthogonally, and a
            // constructor argument would make one of them a parameter of
            // the other.
            | ScalarTy::Blob
            | ScalarTy::Uri
            | ScalarTy::Json => format!("t.{ctor}()"),
        })
    }

    // ── guards ───────────────────────────────────────────────────────────

    fn guard_clause(&self, c: &GuardClause) -> Result<String, String> {
        Ok(match c {
            GuardClause::Open { .. } => "g.OPEN".to_string(),
            GuardClause::Walk(w) => format!("g.walk({})", self.guard_expr(w)?),
        })
    }

    fn guard_expr(&self, w: &GuardExpr) -> Result<String, String> {
        let disjuncts: Vec<String> = w
            .disjuncts
            .iter()
            .map(|d| {
                let atoms: Vec<String> = d
                    .iter()
                    .map(|a| self.guard_atom(a))
                    .collect::<Result<_, _>>()?;
                Ok::<String, String>(format!("g.all({})", atoms.join(", ")))
            })
            .collect::<Result<_, _>>()?;
        Ok(format!("g.any({})", disjuncts.join(", ")))
    }

    fn guard_atom(&self, a: &GuardAtom) -> Result<String, String> {
        Ok(match a {
            GuardAtom::Cmp {
                path, caller, lit, ..
            } => {
                let p = ts::str_lit(&dotted(path));
                match (caller, lit) {
                    (true, _) => format!("g.eq({p})"),
                    (false, Some(e)) => format!("g.eq({p}, {})", self.expr(e)?),
                    (false, None) => {
                        return Err("a guard comparison with neither `$caller` nor a literal".into())
                    }
                }
            }
            GuardAtom::Bare { path, .. } => format!("g.bare({})", ts::str_lit(&dotted(path))),
            GuardAtom::Step { path, inner, .. } => format!(
                "g.step({}, {})",
                ts::str_lit(&dotted(path)),
                self.guard_expr(inner)?
            ),
        })
    }

    // ── release ──────────────────────────────────────────────────────────

    fn release(&self, r: &ReleaseDecl) -> Result<String, String> {
        let effects: Vec<String> = r
            .effects
            .iter()
            .map(|e| self.release_effect(e))
            .collect::<Result<_, _>>()?;
        let tail = if effects.is_empty() {
            String::new()
        } else {
            format!("[{}]", effects.join(", "))
        };
        Ok(match &r.mode {
            ReleaseMode::Open { .. } => format!("release.member.open({tail})"),
            ReleaseMode::Locked { .. } => format!("release.member.locked({tail})"),
            ReleaseMode::When(c) => {
                let disjuncts: Vec<String> = c
                    .disjuncts
                    .iter()
                    .map(|d| {
                        let atoms: Vec<String> = d
                            .iter()
                            .map(|a| {
                                Ok::<String, String>(format!(
                                    "rel.{}({}, {})",
                                    if a.negated { "none" } else { "has" },
                                    ts::str_lit(&a.entity.name),
                                    self.guard_expr(&a.inner)?
                                ))
                            })
                            .collect::<Result<_, _>>()?;
                        Ok::<String, String>(format!("rel.all({})", atoms.join(", ")))
                    })
                    .collect::<Result<_, _>>()?;
                let cond = format!("rel.any({})", disjuncts.join(", "));
                if tail.is_empty() {
                    format!("release.member.when({cond})")
                } else {
                    format!("release.member.when({cond}, {tail})")
                }
            }
        })
    }

    fn release_effect(&self, e: &ReleaseEffect) -> Result<String, String> {
        Ok(match e {
            ReleaseEffect::Remove { entity, field, .. } => format!(
                "rel.remove({})",
                ts::str_lit(&format!("{}.{}", entity.name, field.name))
            ),
            ReleaseEffect::Reassign {
                entity, field, to, ..
            } => {
                let targets: Vec<String> = to
                    .iter()
                    .map(|t| {
                        Ok::<String, String>(match t {
                            ReassignTarget::Owner { .. } => "rel.owner".to_string(),
                            ReassignTarget::Lookup {
                                entity,
                                inner,
                                field,
                                ..
                            } => format!(
                                "rel.lookup({}, {}, {})",
                                ts::str_lit(&entity.name),
                                self.guard_expr(inner)?,
                                ts::str_lit(&field.name)
                            ),
                        })
                    })
                    .collect::<Result<_, _>>()?;
                format!(
                    "rel.reassign({}, {})",
                    ts::str_lit(&format!("{}.{}", entity.name, field.name)),
                    targets.join(", ")
                )
            }
        })
    }

    // ── ops ──────────────────────────────────────────────────────────────

    fn op(&mut self, o: &OpDecl) -> Result<String, String> {
        self.declared = o.params.iter().map(|p| p.name.name.clone()).collect();
        let params: Vec<String> = o
            .params
            .iter()
            .map(|p| self.param(p))
            .collect::<Result<_, _>>()?;
        let params_obj = if params.is_empty() {
            "{}".to_string()
        } else {
            format!("{{ {} }}", params.join(", "))
        };
        let body = match &o.body {
            OpBody::Read(pipe) => self.pipeline(pipe, "b")?,
            OpBody::Write(stmts) => {
                let out: Vec<String> = stmts
                    .iter()
                    .map(|w| self.write(w))
                    .collect::<Result<_, _>>()?;
                format!("[\n    {},\n  ]", out.join(",\n    "))
            }
        };
        // `p` is named even when unused; TypeScript's `noUnusedParameters`
        // ignores an unused parameter that is not followed by a used one, and
        // a body with no parameters never mentions it.
        let head = if o.params.is_empty() { "(b)" } else { "(b, p)" };
        let mut s = format!(
            "op({}, {params_obj}, {head} =>\n  {body})",
            ts::str_lit(&o.name.name)
        );
        if o.flags.unbounded {
            s.push_str("\n  .unbounded()");
        }
        if o.flags.unguarded {
            s.push_str("\n  .unguarded()");
        }
        if o.flags.reproducible {
            s.push_str("\n  .reproducible()");
        }
        if o.flags.nopause {
            s.push_str("\n  .nopause()");
        }
        if o.flags.public {
            s.push_str("\n  .public()");
        }
        if o.flags.download {
            s.push_str("\n  .download()");
        }
        Ok(s)
    }

    // ── routines ─────────────────────────────────────────────────────────

    fn routine(&mut self, r: &RoutineDecl) -> Result<String, String> {
        if r.notify.is_some() {
            return Err(format!(
                "routine `{}` says `notify`, which the CDK cannot spell yet; keep it in `.ordo`",
                r.name.name
            ));
        }
        self.declared = r.params.iter().map(|p| p.name.name.clone()).collect();
        let trigger = match &r.trigger {
            RoutineTrigger::Clock(schedule) => {
                let text = schedule.render();
                match text.strip_prefix("every day ") {
                    Some(time) => format!("daily({})", ts::str_lit(time)),
                    None => format!(
                        "every({})",
                        ts::str_lit(text.strip_prefix("every ").unwrap_or(&text))
                    ),
                }
            }
            RoutineTrigger::Change { pattern, modifiers } => {
                let mut opts: Vec<String> = Vec::new();
                let rendered = modifiers.render();
                let mut words = rendered.split_whitespace();
                while let Some(w) = words.next() {
                    match w {
                        "debounce" => {
                            let d = words.next().unwrap_or_default();
                            opts.push(format!("debounce: {}", ts::str_lit(d)));
                        }
                        "coalesce" => opts.push("coalesce: true".to_string()),
                        other => return Err(format!("unknown trigger modifier `{other}`")),
                    }
                }
                if opts.is_empty() {
                    format!("when({})", ts::str_lit(&pattern.render()))
                } else {
                    format!(
                        "when({}, {{ {} }})",
                        ts::str_lit(&pattern.render()),
                        opts.join(", ")
                    )
                }
            }
        };
        let mut opts = Vec::new();
        if let Some(d) = &r.domain {
            opts.push(format!("in: {}", ts::str_lit(&d.name)));
        }
        opts.push(format!("trigger: {trigger}"));
        if !r.params.is_empty() {
            let params: Vec<String> = r
                .params
                .iter()
                .map(|p| self.param(p))
                .collect::<Result<_, _>>()?;
            opts.push(format!("params: {{ {} }}", params.join(", ")));
        }
        let stmts: Vec<String> = r
            .body
            .iter()
            .map(|w| self.write(w))
            .collect::<Result<_, _>>()?;
        let head = if r.params.is_empty() { "(b)" } else { "(b, p)" };
        let mut s = match &r.each {
            None => format!(
                "routine({}, {{ {} }}, {head} => [\n    {},\n  ])",
                ts::str_lit(&r.name.name),
                opts.join(", "),
                stmts.join(",\n    ")
            ),
            Some(pipe) => {
                // `each -> peer <name> at <field>`: the CDK's `peerAt`.
                let at = if r.peer_at.is_empty() {
                    String::new()
                } else {
                    let pairs: Vec<String> = r
                        .peer_at
                        .iter()
                        .map(|a| {
                            format!("{}: {}", ts::key(&a.peer.name), ts::str_lit(&a.field.name))
                        })
                        .collect();
                    format!(", {{ peerAt: {{ {} }} }}", pairs.join(", "))
                };
                format!(
                    "routine({}, {{ {} }}, {head} =>\n  each({}, [\n    {},\n  ]{at}))",
                    ts::str_lit(&r.name.name),
                    opts.join(", "),
                    self.pipeline(pipe, "b")?,
                    stmts.join(",\n    ")
                )
            }
        };
        if r.flags.unbounded {
            s.push_str("\n  .unbounded()");
        }
        if r.flags.unguarded {
            s.push_str("\n  .unguarded()");
        }
        if r.flags.reproducible {
            s.push_str("\n  .reproducible()");
        }
        if r.flags.nopause {
            s.push_str("\n  .nopause()");
        }
        Ok(s)
    }

    fn param(&self, p: &ParamDecl) -> Result<String, String> {
        let mut s = self.typed(p.ty, p.text_max)?;
        if let Some(m) = &p.max {
            s.push_str(&format!(".max({})", self.expr(m)?));
        }
        if let Some(d) = &p.default {
            s.push_str(&format!(".default({})", self.expr(d)?));
        }
        Ok(format!("{}: {s}", ts::key(&p.name.name)))
    }

    fn write(&self, w: &WriteStmt) -> Result<String, String> {
        Ok(match w {
            WriteStmt::Set {
                binding,
                entity,
                cond,
                fields,
                ..
            } => {
                let f: Vec<String> = fields
                    .iter()
                    .map(|(k, v)| Ok(format!("{}: {}", ts::key(&k.name), self.expr(v)?)))
                    .collect::<Result<_, String>>()?;
                let mut s = format!(
                    "b.set({}, {{ {} }})",
                    ts::str_lit(&entity.name),
                    f.join(", ")
                );
                if let Some(c) = cond {
                    s.push_str(&format!(".where({})", self.cond(c)?));
                }
                if let Some(b) = binding {
                    s.push_str(&format!(".let_({})", ts::str_lit(&b.name)));
                }
                s
            }
            WriteStmt::Del {
                entity,
                cond,
                subtree,
                ..
            } => {
                let mut s = format!("b.del({}, {})", ts::str_lit(&entity.name), self.cond(cond)?);
                if *subtree {
                    s.push_str(".subtree()");
                }
                s
            }
        })
    }

    // ── pipelines ────────────────────────────────────────────────────────

    fn pipeline(&self, p: &Pipeline, base: &str) -> Result<String, String> {
        let mut head = base.to_string();
        for (i, l) in p.lets.iter().enumerate() {
            let LetDecl { name, pipeline, .. } = l;
            let inner_base = format!("b{}", i + 1);
            head = format!(
                "{head}\n    .let_({}, ({inner_base}) => {})",
                ts::str_lit(&name.name),
                self.pipeline(pipeline, &inner_base)?
            );
        }
        let sources: Vec<String> = p
            .sources
            .iter()
            .map(|s| self.source(s))
            .collect::<Result<_, _>>()?;
        let mut out = format!("{head}\n    .source({})", sources.join(", "));
        for s in &p.steps {
            out.push_str(&format!("\n    {}", self.step(s)?));
        }
        Ok(out)
    }

    fn source(&self, s: &Source) -> Result<String, String> {
        let mut out = format!("src({})", ts::str_lit(&s.name.name));
        if !s.args.is_empty() {
            let args: Vec<String> = s
                .args
                .iter()
                .map(|a| match a {
                    SourceArg::Named { name, value, .. } => Ok(format!(
                        "named({}, {})",
                        ts::str_lit(&name.name),
                        self.expr(value)?
                    )),
                    SourceArg::Cond(c) => self.cond(c),
                })
                .collect::<Result<_, String>>()?;
            out.push_str(&format!(".args({})", args.join(", ")));
        }
        if let Some(proj) = &s.projection {
            let items: Vec<String> = proj
                .iter()
                .map(|i| self.proj_item(i))
                .collect::<Result<_, _>>()?;
            out.push_str(&format!(".pick({})", items.join(", ")));
        }
        Ok(out)
    }

    fn proj_item(&self, i: &ProjItem) -> Result<String, String> {
        Ok(match i {
            ProjItem::Star { .. } => "star()".to_string(),
            ProjItem::Exclude { name, .. } => format!("minus({})", ts::str_lit(&name.name)),
            ProjItem::Field { path, .. } => ts::str_lit(&dotted(path)),
            ProjItem::Named { out, value, .. } => {
                format!("as_({}, {})", ts::str_lit(&out.name), self.expr(value)?)
            }
        })
    }

    fn step(&self, s: &Step) -> Result<String, String> {
        Ok(match s {
            Step::Filter { cond, .. } => format!(".where({})", self.cond(cond)?),
            Step::Sort { keys, .. } => {
                let ks: Vec<String> = keys
                    .iter()
                    .map(|k| {
                        Ok(format!(
                            "{}({})",
                            if k.desc { "desc" } else { "asc" },
                            self.expr(&k.expr)?
                        ))
                    })
                    .collect::<Result<_, String>>()?;
                format!(".sort({})", ks.join(", "))
            }
            Step::Take { keys, n, .. } => {
                let count = match n {
                    TakeCount::Lit { n, .. } => int_arg(i128::from(*n)),
                    TakeCount::Param { name } => {
                        if self.declared.contains(&name.name) {
                            format!("p{}", ts::access(&name.name))
                        } else {
                            format!("param({})", ts::str_lit(&name.name))
                        }
                    }
                };
                if keys.is_empty() {
                    format!(".take({count})")
                } else {
                    let ks: Vec<String> = keys
                        .iter()
                        .map(|k| self.expr(k))
                        .collect::<Result<_, String>>()?;
                    format!(".take([{}], {count})", ks.join(", "))
                }
            }
            Step::Group { keys, aggs, .. } => {
                let ks: Vec<String> = keys
                    .iter()
                    .map(|k| self.expr(k))
                    .collect::<Result<_, String>>()?;
                format!(".group([{}], {})", ks.join(", "), self.aggs(aggs)?)
            }
            Step::Reduce { aggs, .. } => format!(".reduce({})", self.aggs(aggs)?),
            Step::Distinct { .. } => ".distinct()".to_string(),
            Step::Match { kind, .. } => match kind {
                MatchKind::Any(s) => format!(".matchAny({})", self.source(s)?),
                MatchKind::None(s) => format!(".matchNone({})", self.source(s)?),
                MatchKind::Ref { path } => {
                    format!(".matchRef({})", ts::str_lit(&dotted(path)))
                }
                MatchKind::On { col } => format!(".matchOn({})", ts::str_lit(&col.name)),
            },
            Step::Append { source, .. } => format!(".append({})", self.source(source)?),
        })
    }

    fn aggs(&self, aggs: &[AggDecl]) -> Result<String, String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut items = Vec::new();
        for a in aggs {
            if !seen.insert(a.out.name.clone()) {
                // The builder keys aggregates by their output name, exactly
                // as `group customer { … }` does, so two aggregates with one
                // name are not representable. The language does not refuse
                // them at parse time; sema is where that belongs. Reported by
                // name rather than silently dropping the second.
                return Err(format!(
                    "two aggregates share the output name `{}`; the builder keys them \
                     by that name, so the pair is not representable",
                    a.out.name
                ));
            }
            items.push(format!("{}: {}", ts::key(&a.out.name), self.agg(a)?));
        }
        Ok(format!("{{ {} }}", items.join(", ")))
    }

    fn agg(&self, a: &AggDecl) -> Result<String, String> {
        let name = a.func.name.as_str();
        let Some(&(_, shape)) = AGGREGATE_SHAPES.iter().find(|(n, _)| *n == name) else {
            return Err(format!("`{name}` is not an aggregate"));
        };
        Ok(match shape {
            AggShape::NoneOrCondition => match &a.cond {
                Some(c) => format!("agg{}({})", ts::access(name), self.cond(c)?),
                None => format!("agg{}()", ts::access(name)),
            },
            AggShape::OneExpr => {
                let arg = a
                    .arg
                    .as_ref()
                    .ok_or("an aggregate is missing its argument")?;
                format!("agg{}({})", ts::access(name), self.expr(arg)?)
            }
            AggShape::ExprAndFraction => {
                let arg = a.arg.as_ref().ok_or("percentile is missing its field")?;
                let Some(Expr::DecimalLit { digits, .. }) = a.arg2.as_ref() else {
                    return Err("percentile's fraction is a decimal literal".into());
                };
                format!(
                    "agg{}({}, {})",
                    ts::access(name),
                    self.expr(arg)?,
                    ts::str_lit(digits)
                )
            }
            AggShape::ExprAndSeparator => {
                let arg = a.arg.as_ref().ok_or("joined is missing its field")?;
                let Some(Expr::StrLit { value, .. }) = a.arg2.as_ref() else {
                    return Err("joined's separator is a text literal".into());
                };
                format!(
                    "agg{}({}, {})",
                    ts::access(name),
                    self.expr(arg)?,
                    ts::str_lit(value)
                )
            }
        })
    }

    // ── conditions ───────────────────────────────────────────────────────

    fn cond(&self, c: &Condition) -> Result<String, String> {
        Ok(match c {
            Condition::Compare { op, lhs, rhs, .. } => format!(
                "{}.{}({})",
                self.expr(lhs)?,
                spell::cmp(*op),
                self.expr(rhs)?
            ),
            Condition::In { expr, list, .. } => {
                let items: Vec<String> = list
                    .iter()
                    .map(|e| self.expr(e))
                    .collect::<Result<_, String>>()?;
                format!("{}.in({})", self.expr(expr)?, items.join(", "))
            }
            Condition::Text { op, lhs, rhs, .. } => format!(
                "{}.{}({})",
                self.expr(lhs)?,
                spell::text_op(*op),
                self.expr(rhs)?
            ),
            Condition::IsNull { expr, negated, .. } => format!(
                "{}.{}()",
                self.expr(expr)?,
                if *negated { "isNotNull" } else { "isNull" }
            ),
            Condition::Since { expr, dur, .. } => {
                format!("{}.since({})", self.expr(expr)?, self.expr(dur)?)
            }
            Condition::Under { expr, id, .. } => {
                format!("{}.under({})", self.expr(expr)?, self.expr(id)?)
            }
            Condition::Above { expr, id, .. } => {
                format!("{}.above({})", self.expr(expr)?, self.expr(id)?)
            }
            Condition::BareBool(e) => format!("bare({})", self.expr(e)?),
            Condition::And { items, .. } => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|i| self.cond(i))
                    .collect::<Result<_, String>>()?;
                format!("and({})", parts.join(", "))
            }
            Condition::Or { items, .. } => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|i| self.cond(i))
                    .collect::<Result<_, String>>()?;
                format!("or({})", parts.join(", "))
            }
            Condition::Not { inner, .. } => format!("not({})", self.cond(inner)?),
        })
    }

    // ── expressions ──────────────────────────────────────────────────────

    fn expr(&self, e: &Expr) -> Result<String, String> {
        Ok(match e {
            Expr::IntLit { value, .. } => format!("lit({})", int_arg(*value)),
            Expr::DecimalLit { digits, .. } => format!("decLit({})", ts::str_lit(digits)),
            Expr::StrLit { value, .. } => format!("lit({})", ts::str_lit(value)),
            Expr::DateLit { y, m, d, .. } => {
                format!("dateLit({})", ts::str_lit(&format!("{y:04}-{m:02}-{d:02}")))
            }
            Expr::DatetimeLit {
                y,
                m,
                d,
                hh,
                mm,
                ss,
                ..
            } => format!(
                "datetimeLit({})",
                ts::str_lit(&format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
            ),
            Expr::DurationLit { n, unit, .. } => format!(
                "durationLit({n}, {})",
                ts::str_lit(spell::duration_unit(*unit))
            ),
            Expr::BoolLit { value, .. } => format!("lit({value})"),
            Expr::NullLit { .. } => "nul()".to_string(),
            Expr::Param { name, .. } => {
                if self.declared.contains(name) {
                    format!("p{}", ts::access(name))
                } else {
                    format!("param({})", ts::str_lit(name))
                }
            }
            Expr::Path { segments, .. } => self.path(segments),
            Expr::Neg { expr, .. } => format!("{}.neg()", self.expr(expr)?),
            Expr::Binary { op, lhs, rhs, .. } => format!(
                "{}.{}({})",
                self.expr(lhs)?,
                spell::bin_op(*op),
                self.expr(rhs)?
            ),
            Expr::FnCall { name, args, .. } => self.fn_call(&name.name, args)?,
            Expr::Cond { arms, else_, .. } => {
                let a: Vec<String> = arms
                    .iter()
                    .map(|CondArm { condition, value }| {
                        Ok(format!(
                            "[{}, {}]",
                            self.cond(condition)?,
                            self.expr(value)?
                        ))
                    })
                    .collect::<Result<_, String>>()?;
                format!("cond([{}], {})", a.join(", "), self.expr(else_)?)
            }
        })
    }

    /// `f.customer.name`, or `path('…')` when a segment is a method name.
    fn path(&self, segments: &[ordo_syntax::Ident]) -> String {
        let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
        let safe = names.iter().all(|n| {
            !n.is_empty()
                && n.chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !is_value_method(n)
        });
        if safe {
            format!("f.{}", names.join("."))
        } else {
            format!(
                "path({})",
                names
                    .iter()
                    .map(|n| ts::str_lit(n))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }

    fn fn_call(&self, name: &str, args: &[Expr]) -> Result<String, String> {
        // `allocate`'s third argument is a bare mode word, not an expression;
        // the builder types it as the closed union, so the emitter passes the
        // word rather than a value.
        if name == "allocate" && args.len() == 3 {
            let Expr::Path { segments, .. } = &args[2] else {
                return Err("`allocate`'s third argument is a mode name".into());
            };
            let mode = dotted(segments);
            if !ALLOCATE_MODES.contains(&mode.as_str()) {
                return Err(format!("unknown allocation mode `{mode}`"));
            }
            return Ok(format!(
                "fn.allocate({}, {}, {})",
                self.expr(&args[0])?,
                self.expr(&args[1])?,
                ts::str_lit(&mode)
            ));
        }
        let a: Vec<String> = args
            .iter()
            .map(|x| self.expr(x))
            .collect::<Result<_, String>>()?;
        Ok(format!("fn{}({})", ts::access(name), a.join(", ")))
    }
}

/// The method names `f.` must not shadow — the same list the generator writes
/// into `lang.ts`, derived from the same tables.
fn is_value_method(name: &str) -> bool {
    spell::ALL_CMP.iter().any(|o| spell::cmp(*o) == name)
        || spell::ALL_TEXT_OPS
            .iter()
            .any(|o| spell::text_op(*o) == name)
        || spell::ALL_BIN_OPS.iter().any(|o| spell::bin_op(*o) == name)
        || matches!(
            name,
            "neg" | "in" | "isNull" | "isNotNull" | "since" | "under" | "above" | "node"
        )
}

fn dotted(path: &[ordo_syntax::Ident]) -> String {
    path.iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// An integer literal argument, exact.
///
/// A `number` above 2^53 would arrive at `lit()` already rounded, so anything
/// outside the safe range is emitted as a bigint. The builder refuses an
/// unsafe `number` at run time as well; both halves are needed, because only
/// one of them is present when a human writes the call.
fn int_arg(v: i128) -> String {
    const SAFE: i128 = 9_007_199_254_740_991;
    if v.abs() <= SAFE {
        v.to_string()
    } else {
        format!("{v}n")
    }
}

/// The unused-import guard, in Rust: a name in [`IMPORTABLE`] that the
/// emitter can never produce would ride into every fixture and fail `tsc`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_boundaries_are_respected() {
        assert!(mentions("not(f.x)", "not"));
        assert!(!mentions("f.notes", "not"));
        assert!(mentions("a, f, b", "f"));
        assert!(!mentions("fn.year(x)", "f"));
    }

    #[test]
    fn large_integers_do_not_round() {
        assert_eq!(int_arg(3), "3");
        assert_eq!(int_arg(9_007_199_254_740_993), "9007199254740993n");
    }
}
