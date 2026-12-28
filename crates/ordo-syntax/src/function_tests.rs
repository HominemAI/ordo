//! The `function` declaration (`plan-backend-functions.md` §4.1).

use crate::decl::FunctionDecl;
use crate::declparse::parse_program;

fn one(src: &str) -> FunctionDecl {
    let p = parse_program(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    assert_eq!(p.functions.len(), 1, "{src}");
    p.functions[0].clone()
}

fn refused(src: &str) -> String {
    match parse_program(src) {
        Ok(_) => panic!("parsed: {src}"),
        Err(e) => e.message,
    }
}

#[test]
fn a_page_called_function_parses_with_every_clause() {
    let f = one("function suggestTitle in notes {\n\
           call($text: text) -> json by member\n\
           code \"fn/suggest-title.js\"\n\
           egress api.anthropic.com, \"my-model.example.com\"\n\
           secrets llmKey, otherKey\n\
           uses oneNote, retitleNote\n\
           limit wall 30s, cpu 2s, memory 64 mb\n\
           nopause\n\
         }\n");
    assert_eq!(f.name.name, "suggestTitle");
    assert_eq!(f.domain.as_ref().unwrap().name, "notes");
    assert_eq!(f.params.len(), 1);
    assert_eq!(f.params[0].name.name, "text");
    assert_eq!(f.returns.name, "json");
    assert_eq!(f.by.name, "member");
    assert_eq!(f.code, "fn/suggest-title.js");
    let hosts: Vec<&str> = f.egress.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(hosts, ["api.anthropic.com", "my-model.example.com"]);
    let secrets: Vec<&str> = f.secrets.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(secrets, ["llmKey", "otherKey"]);
    let uses: Vec<&str> = f.uses.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(uses, ["oneNote", "retitleNote"]);
    assert_eq!(f.limits.wall_ms, Some(30_000));
    assert_eq!(f.limits.cpu_ms, Some(2_000));
    assert_eq!(f.limits.memory_bytes, Some(64 * 1024 * 1024));
    assert!(f.nopause);
}

/// Owner, 2026-12-24: an `egress` line takes `*.example.com` and `*`. The
/// form is the schema's to check; the parser reads them as written.
#[test]
fn an_egress_line_lexes_both_wildcard_forms() {
    let f = one("function f {\n\
           call() -> json\n\
           code \"fn/f.js\"\n\
           egress *.example.com, api.other.com, *, \"*.my-model.example.com\"\n\
           secrets k\n\
         }\n");
    let hosts: Vec<&str> = f.egress.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(
        hosts,
        [
            "*.example.com",
            "api.other.com",
            "*",
            "*.my-model.example.com"
        ]
    );
    assert_eq!(f.secrets.len(), 1, "the clause after `*` still parses");
    let f = one("function g {\n  call() -> json\n  code \"fn/g.js\"\n  egress *\n}\n");
    assert_eq!(f.egress[0].name, "*");
}

#[test]
fn a_minimal_function_defaults_to_member_and_no_limits() {
    let f = one("function hello {\n  call() -> json\n  code \"fn/hello.js\"\n}\n");
    assert_eq!(f.by.name, "member");
    assert!(f.params.is_empty());
    assert!(f.egress.is_empty());
    assert!(f.uses.is_empty(), "a function without `uses` reaches no op");
    assert_eq!(f.limits.wall_ms, None);
    assert!(!f.nopause);
}

#[test]
fn a_function_sits_beside_ops_and_entities() {
    let p = parse_program(
        "domain notes\nentity notes { title: text }\n\
         function hello {\n  call() -> json\n  code \"fn/hello.js\"\n}\n\
         op allNotes = notes[title]\n",
    )
    .unwrap();
    assert_eq!(p.functions.len(), 1);
    assert_eq!(p.ops.len(), 1);
    assert_eq!(p.entities.len(), 1);
}

#[test]
fn a_function_without_call_or_code_is_refused_by_name() {
    assert!(refused("function f {\n  code \"fn/f.js\"\n}\n").contains("`call(...) -> json`"));
    assert!(refused("function f {\n  call() -> json\n}\n").contains("no `code"));
    assert!(refused("function f {\n  code \"fn/f.js\"\n}\n").contains("no wake-up"));
}

#[test]
fn unbuilt_wake_ups_and_clauses_say_so() {
    assert!(refused("function f {\n  call() -> json\n  webhook x\n}\n").contains("not built yet"));
    assert!(
        refused("function f {\n  trigger every 5m\n  webhook x\n}\n").contains("not built yet")
    );
}

/// Increment 5: a function woken by a schedule or a change, in the
/// routine trigger grammar, followed by its other clauses.
#[test]
fn a_triggered_function_parses_with_a_schedule_or_a_change() {
    use crate::decl::RoutineTrigger;
    let f = one("function nightlyDigest in notes {\n\
           trigger every day 07:00Z\n\
           code \"fn/digest.js\"\n\
           egress api.anthropic.com\n\
           nopause\n\
         }\n");
    let (t, _) = f.trigger.as_ref().expect("a trigger");
    assert_eq!(t.render(), "every day 07:00Z");
    assert!(f.params.is_empty());
    assert_eq!(f.returns.name, "json");
    assert!(f.nopause);
    assert_eq!(f.egress.len(), 1);

    let f = one(
        "function stamp {\n  trigger when notes.tasks.created debounce 60s\n  \
                 code \"fn/s.js\"\n}\n",
    );
    let Some((RoutineTrigger::Change { pattern, .. }, _)) = &f.trigger else {
        panic!("a change trigger");
    };
    assert_eq!(pattern.render(), "notes.tasks.created");
    assert_eq!(
        f.trigger.as_ref().unwrap().0.render(),
        "when notes.tasks.created debounce 1m"
    );

    // A clause word after a `.` is a pattern segment: an entity named `code`.
    let f = one("function c {\n  trigger when notes.code.created\n  code \"fn/c.js\"\n}\n");
    assert_eq!(f.trigger.unwrap().0.render(), "when notes.code.created");

    // The clause may come after the others too.
    let f = one("function late {\n  code \"fn/l.js\"\n  trigger every 15m\n}\n");
    assert_eq!(f.trigger.unwrap().0.render(), "every 15m");

    // A page-called function has none.
    assert!(one("function p {\n  call() -> json\n  code \"p.js\"\n}\n")
        .trigger
        .is_none());
}

#[test]
fn a_function_has_one_wake_up() {
    assert!(
        refused("function f {\n  call() -> json\n  trigger every 5m\n  code \"f.js\"\n}\n")
            .contains("one wake-up")
    );
    assert!(
        refused("function f {\n  trigger every 5m\n  trigger every 10m\n  code \"f.js\"\n}\n")
            .contains("one `trigger` clause")
    );
    assert!(refused("function f {\n  code \"f.js\"\n}\n").contains("no wake-up"));
    assert!(refused("function f {\n  trigger every 5m\n}\n").contains("no `code"));
    assert!(
        refused("function f {\n  trigger\n  code \"f.js\"\n}\n").contains("`every …` or `when …`")
    );
    assert!(
        refused("function f {\n  trigger at noon\n  code \"f.js\"\n}\n")
            .contains("a trigger is `every …` or `when …`")
    );
}

#[test]
fn a_glued_size_names_the_spelling_that_works() {
    let toks = crate::lexer::lex("limit memory 64mb");
    let msg = format!("{:?}", toks.unwrap_err());
    assert!(msg.contains("`64 mb`"), "{msg}");
}

#[test]
fn an_unknown_limit_is_refused() {
    assert!(
        refused("function f {\n  call() -> json\n  code \"f.js\"\n  limit disk 3 mb\n}\n")
            .contains("unknown limit `disk`")
    );
}

/// `uses` and `unguarded` follow a trigger clause as any clause does.
#[test]
fn a_triggered_function_takes_uses_and_unguarded() {
    let f = one(
        "function stamp {\n  trigger when notes.tasks.created\n  unguarded\n  \
                 uses saveStamp, openTasks\n  code \"fn/s.js\"\n}\n",
    );
    assert!(f.unguarded && !f.nopause);
    assert_eq!(f.uses.len(), 2);
    assert!(!one("function s {\n  trigger every 5m\n  code \"fn/s.js\"\n}\n").unguarded);
}
