//! `each -> peer <name> at <field>` at compile (owner, 2026-12-22,
//! `federation-service-calls-past-own-space` ask 9): an `each` routine
//! names the field of its row that holds the id of the tenant it calls at
//! a peer. The file names a field, never a space id.
//!
//! What it proves: the form compiles over a real program; a field the row
//! does not carry, a field that is not `text`, and a peer the file does not
//! declare are each refused `invalid_routine`, by name.
//!
//! A regression looks like one of the 3 compiling, or a refusal that does
//! not name the field, its type or the declared peers.

use ordo_conformance::Fixture;

const BILLING: &str = r#"domain billing @ 1.0.0

peer product {
  std.meter.list
}

external meters from product.meter shared {
  id: text <- id
  total: int <- total
}

entity accounts {
  productTenant: text?
  seats: int = 0
  meter -> meters
}

entity dailyUsage {
  account -> accounts
  day: date
  total: int
}
"#;

fn checks(routine: &str) -> Result<(), String> {
    Fixture::from_source(&format!("{BILLING}{routine}"), "").map(|_| ())
}

/// The routine with `at` naming `field` and `peer`.
fn nightly(peer: &str, field: &str) -> String {
    format!(
        "routine nightlyUsage in billing {{\n  trigger every day 02:00Z\n  run($today: date):\n    \
         accounts(productTenant is not null)[id, productTenant, seats, total: meter.total]\n    \
         each -> peer {peer} at {field}\n      \
         set dailyUsage {{ account: id, day: $today, total: total }}\n}}\n"
    )
}

#[test]
fn an_each_routine_names_the_field_that_holds_its_tenant() {
    checks(&nightly("product", "productTenant")).expect("the form compiles");
}

#[test]
fn a_field_the_row_does_not_carry_is_refused() {
    let e = checks(&nightly("product", "tenant")).expect_err("no `tenant` in the row");
    assert!(e.contains("invalid_routine"), "{e}");
    assert!(e.contains("`tenant` is not a field of the row"), "{e}");
    assert!(
        e.contains("`productTenant`"),
        "the row's fields are listed: {e}"
    );
}

#[test]
fn a_field_that_cannot_hold_a_space_id_is_refused() {
    let e = checks(&nightly("product", "seats")).expect_err("`seats` is an int");
    assert!(e.contains("invalid_routine"), "{e}");
    assert!(e.contains("`seats` is a `int` field"), "{e}");
    assert!(e.contains("`text`"), "{e}");
}

#[test]
fn a_peer_the_file_does_not_declare_is_refused() {
    let e = checks(&nightly("billing2", "productTenant")).expect_err("no peer `billing2`");
    assert!(e.contains("invalid_routine"), "{e}");
    assert!(e.contains("`peer billing2 at productTenant`"), "{e}");
    assert!(e.contains("it declares `product`"), "{e}");
}
