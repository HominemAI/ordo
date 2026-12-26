//! `ordo check` on backend functions: the notes v2 example passes, and a
//! function's secrets must be declared and reachable.

const V2: &str = include_str!("../../../examples/notes-v2/notes.ordo");

#[test]
fn notes_v2_checks_and_lists_its_function() {
    let out = ordo_cli::check(V2).expect("notes v2 checks");
    assert!(out.contains("FUNCTIONS"), "{out}");
    assert!(
        out.contains("suggestTitle($text: text) -> json by member"),
        "{out}"
    );
}

#[test]
fn a_function_using_an_undeclared_secret_is_refused() {
    let src = V2.replace("secret llmKey for api.anthropic.com\n", "");
    let e = ordo_cli::check(&src).expect_err("an undeclared secret");
    assert!(e.contains("declares no such secret"), "{e}");
    assert!(e.contains("llmKey"), "{e}");
}

#[test]
fn a_secret_bound_to_no_egress_host_is_refused_naming_both() {
    let src = V2.replace(
        "secret llmKey for api.anthropic.com",
        "secret llmKey for api.openai.com",
    );
    let e = ordo_cli::check(&src).expect_err("an unreachable secret");
    assert!(
        e.contains("api.openai.com") && e.contains("api.anthropic.com"),
        "{e}"
    );
}

/// Increment 5: a triggered function checks and is listed with what wakes
/// it, and its manifest says so.
#[test]
fn a_triggered_function_is_listed_with_its_trigger() {
    let src = format!(
        "{V2}\nfunction nightlyDigest in notes {{\n  trigger every day 07:00Z\n  \
         code \"fn/digest.js\"\n  egress api.anthropic.com\n  secrets llmKey\n}}\n"
    );
    let out = ordo_cli::check(&src).expect("a triggered function checks");
    assert!(
        out.contains("nightlyDigest (trigger every day 07:00Z)  code fn/digest.js"),
        "{out}"
    );
    let program = ordo_syntax::parse_program(&src).unwrap();
    let schema = ordo_schema::build(&program).unwrap();
    let registry = ordo_sema::Registry::from_program(&program);
    let doc = ordo_plan::artifact::program_artifact(&schema, &registry).unwrap();
    let f = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "nightlyDigest")
        .unwrap();
    assert_eq!(f["wake"], "trigger");
    assert_eq!(f["trigger"], "every day 07:00Z");
    let page = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "suggestTitle")
        .unwrap();
    assert_eq!(page["wake"], "call");
    assert!(
        page.get("trigger").is_none(),
        "a page function's manifest is unchanged"
    );
}
