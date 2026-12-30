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

const SHOP: &str = "domain shop @ 1.0.0

entity orders {
  title:  text
  status: text = \"new\"
}

entity diary {
  who:  id
  body: text
  access read  who == $caller
  access write who == $caller
}

op seen($id: id) = set orders(id == $id) { status: \"seen\" }
op addOrder($title: text) = set orders { title: $title }
op openOrders = orders(status == \"new\")[id, title]
op write($body: text) = set diary { who: $caller, body: $body }
op pages = diary[id, body]
op pagesAgain = pages[body]
";

fn shop(wake: &str, uses: &str) -> Result<String, String> {
    ordo_cli::check(&format!(
        "{SHOP}\nfunction f in shop {{\n  {wake}\n  code \"fn/f.js\"\n  uses {uses}\n}}\n"
    ))
}

/// The ops a triggered function calls are held to a routine's rules: no
/// `$caller`, and under a change no row the change does not lead to.
#[test]
fn a_triggered_functions_ops_are_held_to_a_routines_rules() {
    const EVERY: &str = "trigger every 5m";
    const WHEN: &str = "trigger when shop.orders.created";
    let out = shop(EVERY, "seen, addOrder, openOrders, pages").expect("a schedule");
    assert!(
        out.contains("uses seen, addOrder, openOrders, pages"),
        "{out}"
    );
    shop(WHEN, "seen, openOrders").expect("a change, within its rows");

    let e = shop(WHEN, "addOrder").expect_err("a create reaches past the changed rows");
    assert!(
        e.contains("routine_out_of_bound") || e.contains("is woken by a change"),
        "{e}"
    );
    assert!(
        e.contains("function `f`, op `addOrder`,") && e.contains("`unguarded` in the function"),
        "{e}"
    );
    let out = shop(&format!("{WHEN}\n  unguarded"), "addOrder").expect("ranges wider on purpose");
    assert!(out.contains("(unguarded)"), "{out}");

    let e = shop(EVERY, "write").expect_err("the op reads $caller");
    assert!(
        e.contains("reads `$caller`") && e.contains("`function:f`"),
        "{e}"
    );
    // Composing a guarded op needs the caller its guards name.
    let e = shop(EVERY, "pagesAgain").expect_err("the composed op's guards need $caller");
    assert!(
        e.contains("op `pagesAgain`") && e.contains("has no caller"),
        "{e}"
    );
    // The same ops from the page are the caller's business.
    shop("call() -> json", "write, pagesAgain, addOrder").expect("a page call has a caller");
}

/// No program reaches a revert of a tenant: a function names the program's
/// own ops only, and a routine's body holds writes and no calls.
#[test]
fn no_function_or_routine_names_a_revert() {
    for op in ["std.deployment.planRevert", "std.deployment.revertGroup"] {
        for wake in ["trigger every 5m", ""] {
            shop(wake, &format!("openOrders, {op}")).expect_err(op);
        }
        let routine = format!(
            "{SHOP}\nroutine r in shop {{\n  trigger every 5m\n  run:\n    \
             {op}(tenant: \"spc_a\", group: \"grp_a\")\n}}\n"
        );
        ordo_cli::check(&routine).expect_err(op);
    }
    // What is left is the name: the same shapes check without it.
    shop("trigger every 5m", "openOrders").expect("a function");
    let routine = format!(
        "{SHOP}\nroutine r in shop {{\n  trigger every 5m\n  run:\n    \
         set orders(status == \"new\") {{ status: \"seen\" }}\n}}\n"
    );
    ordo_cli::check(&routine).expect("a routine");
}
