//! `each -> peer <name> at <field>` (owner, 2026-12-22,
//! `federation-service-calls-past-own-space` ask 9): an `each` routine
//! names the field of each row that holds the id of the tenant it calls at
//! that peer. What the parser decides on its own.
//!
//! A regression looks like the line parsing in a plain body (which has no
//! row), the same peer named twice, or `peer` ceasing to be an ordinary
//! name elsewhere in a body.

use ordo_syntax::parse_program;

const NIGHTLY: &str = r#"
routine nightlyUsage in billing {
  trigger every day 02:00Z
  run($today: date):
    accounts(productTenant is not null)[id, productTenant, total: meter.total]
    each -> peer product at productTenant
      set dailyUsage { account: id, day: $today, total: total }
}
"#;

#[test]
fn an_each_routine_names_the_field_that_holds_its_tenant() {
    let p = parse_program(NIGHTLY).expect("parses");
    let r = &p.routines[0];
    assert!(r.each.is_some());
    assert_eq!(r.peer_at.len(), 1);
    assert_eq!(r.peer_at[0].peer.name, "product");
    assert_eq!(r.peer_at[0].field.name, "productTenant");
    assert_eq!(r.body.len(), 1, "the writes follow the line");
}

#[test]
fn each_peer_is_named_once_and_several_peers_may_be_named() {
    let two = NIGHTLY.replace(
        "each -> peer product at productTenant",
        "each -> peer product at productTenant peer crm at crmTenant",
    );
    let p = parse_program(&two).expect("2 peers parse");
    let names: Vec<&str> = p.routines[0]
        .peer_at
        .iter()
        .map(|a| a.peer.name.as_str())
        .collect();
    assert_eq!(names, ["product", "crm"]);

    let twice = NIGHTLY.replace(
        "each -> peer product at productTenant",
        "each -> peer product at productTenant peer product at other",
    );
    let e = parse_program(&twice).expect_err("the same peer twice");
    assert!(
        e.message.contains("`peer product at …` is written twice"),
        "{e:?}"
    );
}

#[test]
fn an_each_that_names_none_has_none() {
    let plain = NIGHTLY.replace(" peer product at productTenant", "");
    let p = parse_program(&plain).expect("parses");
    assert!(p.routines[0].peer_at.is_empty());
}

#[test]
fn a_plain_body_has_no_row_to_name_a_tenant() {
    let src = r#"
routine sweep {
  trigger every 5m
  run:
    peer product at productTenant
    set alerts { key: "x", title: "y" }
}
"#;
    let e = parse_program(src).expect_err("a plain body has no row");
    assert!(e.message.contains("follows `each ->`"), "{e:?}");
    assert!(e.message.contains("default space"), "{e:?}");
}
