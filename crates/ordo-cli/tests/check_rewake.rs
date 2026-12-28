//! `ordo check` warns about a routine or triggered function that wakes
//! itself (owner, 2026-12-26). A regression reads as a self-waking listener
//! with no warning, as a warning on one that cannot wake itself, or as a
//! refusal of either.

mod support;

use ordo_cli::Sources;

const SHOP: &str = "domain shop @ 1.0.0

entity customers {
  name: text
}

entity orders {
  customer -> customers owned
  code:     text? unique
  status:   text = \"new\"
  seen:     bool = false
  seenAt:   datetime?
}

entity lines {
  order -> orders owned
  qty:   int
}

op mark($id: id) = set orders { id: $id, seen: true }
op markOnce($id: id) = set orders(id == $id and seen == false) { seen: true }
op stamp($id: id, $at: datetime) = set orders(id == $id and seenAt is null) { seenAt: $at }
op stampOr($id: id, $at: datetime = null) = set orders(id == $id and seenAt is null) { seenAt: $at }
op unmark($id: id) = set orders { id: $id, seen: false }
op rename($id: id) = set orders(id == $id and seen == false) { status: \"seen\" }
op addOrder($customer: id) = set orders { customer: $customer }
op upsert($customer: id, $code: text) = set orders { customer: $customer, code: $code }
op drop($id: id) = del orders(id == $id)
op dropCustomer($id: id) = del customers(id == $id)
op touchLine($id: id) = set lines { id: $id, qty: 1 }
op openOrders = orders(status == \"new\")[id]
";

/// The self-waking warnings of `decl` in the shop, once it has checked.
fn warned(decl: &str) -> Vec<String> {
    let text = format!("{SHOP}\n{decl}\n");
    let src = Sources::from_parts(vec![("shop.ordo".to_string(), text)]);
    ordo_cli::check_sources(&src)
        .unwrap_or_else(|e| panic!("a warning never refuses: {e}\n{decl}"));
    ordo_cli::check_warnings(&src)
        .into_iter()
        .filter(|w| w.contains("is woken by"))
        .collect()
}

fn function(kind: &str, clauses: &str) -> Vec<String> {
    warned(&format!(
        "function f in shop {{\n  trigger when shop.orders.{kind}\n  code \"fn/f.js\"\n  {clauses}\n}}"
    ))
}

fn routine(kind: &str, run: &str) -> Vec<String> {
    warned(&format!(
        "routine r in shop {{\n  trigger when shop.orders.{kind}\n  run{run}\n}}"
    ))
}

#[test]
fn a_function_that_wakes_itself_is_warned_about() {
    let w = function("converged debounce 5s coalesce", "uses openOrders, mark");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].starts_with("warning: shop.ordo:"), "{}", w[0]);
    assert!(
        w[0].ends_with(
            "function `f` is woken by `shop.orders.converged`, and its op `mark` converges \
             `orders`: a run can wake it again. Give the write a condition that is false once \
             it has run."
        ),
        "{}",
        w[0]
    );
    // Every op that does it is named, and the changes it could listen to.
    let w = function("written", "unguarded\n  uses mark, addOrder, touchLine");
    assert!(
        w[0].contains("its op `mark` converges `orders` and its op `addOrder` creates `orders`")
            && w[0].ends_with("or listen to a narrower change: `deleted`."),
        "{w:?}"
    );
}

#[test]
fn a_routine_that_wakes_itself_is_warned_about() {
    let w = routine(
        "written",
        ":\n    set orders(seen == false) { status: \"x\" }",
    );
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains(
            "routine `r` is woken by `shop.orders.written`, and its body converges `orders`"
        ) && w[0].ends_with("or listen to a narrower change: `created` or `deleted`."),
        "{}",
        w[0]
    );
    for each in [
        "orders(seen == false)[id] each ->\n set orders { id: id, status: \"x\" }",
        // The row's `id` is another row's.
        "lines(qty == 1)[id: order] each ->\n set orders { id: id, seen: true }",
    ] {
        assert_eq!(
            routine("converged", &format!(":\n    {each}")).len(),
            1,
            "{each}"
        );
    }
}

/// Which kinds a write raises, as the trigger engine classifies them.
#[test]
fn only_the_kind_it_listens_to_counts() {
    for (kind, clauses, warns) in [
        ("created", "uses mark", false),
        ("converged", "uses touchLine, openOrders", false),
        ("deleted", "uses mark", false),
        ("ingested", "unguarded\n  uses addOrder, mark", false),
        ("fed", "uses mark", false),
        ("reverted", "uses mark", false),
        ("*", "uses mark", true),
        ("created", "unguarded\n  uses addOrder", true),
        ("converged", "unguarded\n  uses addOrder", false),
        // Creates or converges, by its unique key.
        ("created", "unguarded\n  uses upsert", true),
        ("converged", "unguarded\n  uses upsert", true),
        // A bounded run on `deleted` reaches only rows that are gone.
        ("deleted", "uses drop", false),
        ("deleted", "unguarded\n  uses drop", true),
        ("written", "uses drop", true),
        // Deleting a customer deletes the orders it owns.
        ("deleted", "unguarded\n  uses dropCustomer", true),
        ("written", "uses dropCustomer", true),
    ] {
        let w = function(kind, clauses);
        assert_eq!(!w.is_empty(), warns, "{kind}, {clauses}: {w:?}");
    }
}

/// The advice the warning gives silences it, and only when it holds.
#[test]
fn a_condition_the_write_turns_false_is_not_warned_about() {
    assert!(function("converged", "uses markOnce, stamp").is_empty());
    for run in [
        ":\n    set orders(status != \"done\") { status: \"done\" }",
        ":\n    set orders(not seen) { seen: true }",
        "($now: datetime):\n    set orders(seenAt is null) { seenAt: $now }",
        ":\n    orders(seen == false)[id] each ->\n      set orders { id: id, seen: true }",
    ] {
        let w = routine("written", run);
        assert!(w.is_empty(), "{run}: {w:?}");
    }
    // The condition reads a field the write leaves alone.
    assert_eq!(function("converged", "uses rename").len(), 1);
    // A parameter that defaults to null may leave the field null.
    assert_eq!(function("converged", "uses stampOr").len(), 1);
    // Another op makes the condition true again.
    let w = function("converged", "uses markOnce, unmark");
    assert!(
        w[0].contains("`markOnce`") && w[0].contains("`unmark`"),
        "{w:?}"
    );
    // A row the same listener creates meets the condition.
    let w = function("converged", "unguarded\n  uses markOnce, addOrder");
    assert!(w[0].contains("its op `markOnce` converges"), "{w:?}");
}

#[test]
fn a_schedule_and_a_page_call_are_never_warned_about() {
    for wake in ["trigger every 5m", "call() -> json"] {
        let w = warned(&format!(
            "function f in shop {{\n  {wake}\n  code \"fn/f.js\"\n  uses mark\n}}"
        ));
        assert!(w.is_empty(), "{wake}: {w:?}");
    }
}

/// The command prints it on stderr and still exits 0.
#[test]
fn the_command_warns_and_exits_0() {
    let dir = std::env::temp_dir().join(format!("ordo-rewake-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("shop.ordo");
    std::fs::write(
        &file,
        format!(
            "{SHOP}\nroutine r {{\n  trigger when shop.orders.converged\n  \
             run:\n    set orders(seen == true) {{ status: \"x\" }}\n}}\n"
        ),
    )
    .unwrap();
    let out = support::ordo().arg("check").arg(&file).output().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("routine `r` is woken by"), "{err}");
    assert_eq!(out.status.code(), Some(0), "{err}");
}
