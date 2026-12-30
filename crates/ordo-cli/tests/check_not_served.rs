//! `ordo check` names what a program declares and the host does not act on
//! (board `check-accepts-4-things-in-silence`). A regression reads as a
//! declaration accepted in silence, as a warning on one that works, or as a
//! refusal of a file the language reference says is legal.

mod support;

use ordo_cli::{check_sources, check_warnings, Sources};

fn one(text: &str) -> Sources {
    Sources::from_parts(vec![("shop.ordo".to_string(), text.to_string())])
}

/// The report, and the warnings that carry a name.
fn checked(text: &str) -> (String, Vec<String>) {
    let src = one(text);
    let report = check_sources(&src).unwrap_or_else(|e| panic!("a warning never refuses: {e}"));
    let named = check_warnings(&src)
        .into_iter()
        .filter(|w| w.contains(": ["))
        .collect();
    (report, named)
}

#[test]
fn an_auth_block_is_warned_about_with_the_settings_for_its_clauses() {
    let (_, w) = checked(
        "domain shop @ 1.0.0\n\nauth {\n  methods passkey, work\n  \
         provider work kind oidc, label \"Work\"\n  secondFactor required\n  \
         session token 1h, max 12h\n}\n\nentity notes { body: text }\n",
    );
    assert_eq!(
        w,
        vec![
            "warning: shop.ordo:3:1: [auth_not_enforced] the `auth` block is recorded and not \
             yet enforced: sign-in follows the deployment's settings, whatever the block says. \
             Set `ORDO_AUTH_METHODS`, `ORDO_AUTH_WORK_*`, `ORDO_AUTH_SECOND_FACTOR`, \
             `ORDO_SESSION_SECS` and `ORDO_SESSION_MAX_SECS` on the deployment"
        ]
    );
    let (_, w) = checked("domain shop @ 1.0.0\n\nauth {\n}\n\nentity notes { body: text }\n");
    assert!(
        w[0].ends_with("Set `ORDO_AUTH_METHODS` on the deployment"),
        "{w:?}"
    );
}

/// Every setting the warning can name is one `docs/settings.md` documents.
#[test]
fn the_settings_it_names_are_documented() {
    let (_, w) = checked(
        "domain shop @ 1.0.0\n\nauth {\n  methods passkey, google\n  \
         provider google preset google\n  passkeyName \"Shop\"\n  provisioning open\n  \
         selfServe on\n  guest on, keep 7d\n  linking on, window 5m\n  \
         secondFactor optional\n  userVerification required\n  \
         session token 1h, max 12h\n  remember on, idle 30d, max none\n}\n\n\
         entity notes { body: text }\n",
    );
    let settings = include_str!("../../../docs/settings.md");
    let named: Vec<&str> = w[0].split('`').filter(|s| s.starts_with("ORDO_")).collect();
    assert_eq!(named.len(), 16, "{named:?}");
    for s in named {
        let row = s.replace("ORDO_AUTH_GOOGLE_*", "ORDO_AUTH_<NAME>_CLIENT_ID");
        assert!(settings.contains(&format!("`{row}`")), "{row}");
    }
}

#[test]
fn a_blob_the_door_refuses_is_warned_about_and_printed_as_declared() {
    let (report, w) = checked(
        "domain shop @ 1.0.0\n\nentity docs {\n  plain: blob?\n  a: blob private?\n  \
         b: blob? sealed\n  c: blob inline?\n}\n",
    );
    for line in [
        "    plain: blob  [nullable]\n",
        "    a: blob private  [nullable]\n",
        "    b: blob sealed  [nullable]\n",
        "    c: blob inline  [nullable]\n",
    ] {
        assert!(report.contains(line), "{line}{report}");
    }
    let advice = "Declare it `blob?`: Ordo encrypts those files before it stores them";
    assert_eq!(
        w,
        vec![
            format!(
                "warning: shop.ordo:5:3: [blob_private_not_served] `docs.a` is `blob private`, \
                 and the host refuses its uploads and reads, because the path for a file the \
                 client encrypts is not built. {advice}"
            ),
            format!(
                "warning: shop.ordo:6:3: [blob_sealed_not_served] `docs.b` is `blob sealed`, \
                 and the host refuses its uploads and reads. {advice}"
            ),
            format!(
                "warning: shop.ordo:7:3: [blob_inline_not_served] `docs.c` is `blob inline`, \
                 and the host refuses its uploads, so the field stays empty. {advice}"
            ),
        ]
    );
}

/// A guard takes `$caller` or a literal. Anything else passes the check, and
/// then no update or delete under the guard can be planned.
#[test]
fn a_guard_that_compares_two_fields_is_warned_about() {
    let guarded = |write: &str| {
        checked(&format!(
            "domain shop @ 1.0.0\n\nentity orgs {{ name: text }}\n\
             entity people {{\n  org -> orgs\n}}\n\
             entity tickets {{\n  title: text\n  live: bool = true\n  owner -> members\n  \
             buyer -> people\n  assignee -> people\n  access read owner == $caller\n  \
             access write {write}\n}}\n"
        ))
        .1
    };
    assert_eq!(
        guarded("owner == $caller and buyer.org == assignee.org"),
        vec![
            "warning: shop.ordo:14:37: [guard_not_comparable] `access write` on `tickets` \
             compares `buyer.org` with another field or an expression, which no guard can do: \
             every update and delete under this guard fails, and a create never counts the \
             comparison as true. A guard compares with `$caller` or a literal only: take the \
             comparison out"
        ]
    );
    for fine in [
        "owner == $caller and title == \"x\"",
        "owner == $caller and live == true",
        "owner == $caller and live",
    ] {
        assert!(guarded(fine).is_empty(), "{fine}");
    }
}

/// A sealed field that is not a file still says how it is opened.
#[test]
fn a_program_with_none_of_them_has_no_named_warning() {
    let (report, w) =
        checked("domain shop @ 1.0.0\n\nentity docs {\n  file: blob?\n  pin: text sealed\n}\n");
    assert!(w.is_empty(), "{w:?}");
    assert!(
        report.contains("pin: text  [sealed (opened by the host"),
        "{report}"
    );
}

#[test]
fn a_public_op_says_whose_rows_it_reaches() {
    let (report, _) = checked(
        "domain shop @ 1.0.0\n\nentity plans {\n  name: text\n  price: money(2)\n  public\n}\n\n\
         op allPlans public = plans[name] sort name take 50\n\
         op paid public = plans(price > 0)[name] sort name take 50\n\
         op through public = allPlans(name == \"a\")[name]\n\
         op ask($name: text) public = set plans { name: $name, price: 0.00 }\n\
         op mine = plans[name] sort name take 50\n",
    );
    let after = |op: &str| {
        let at = report
            .find(&format!("\n  {op}"))
            .unwrap_or_else(|| panic!("no {op}: {report}"));
        let rest = &report[at + 1..];
        let end = rest.find("reaches").unwrap_or(rest.len());
        rest[..end].to_string()
    };
    let reads = "(public: anyone may call it, with no token; such a call reads the deployment's \
                 own space only, never a tenant's)";
    assert!(after("allPlans").contains(reads), "{report}");
    assert!(
        after("allPlans").contains("serves: any row of `plans` (the op has no condition)"),
        "{report}"
    );
    for op in ["paid", "through"] {
        assert!(
            after(op).contains("serves: the rows its condition admits"),
            "{op}: {report}"
        );
    }
    let ask = after("ask");
    assert!(
        ask.contains("reads and writes the deployment's own space only, never a tenant's)"),
        "{report}"
    );
    assert!(!ask.contains("serves:"), "{report}");
    let mine = after("mine");
    assert!(
        !mine.contains("public") && !mine.contains("serves:"),
        "{mine}"
    );
}

/// The command prints the warning on stderr and still exits 0.
#[test]
fn the_command_warns_and_exits_0() {
    let out = support::ordo()
        .arg("check")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/syntax/16-files-blob-and-uri.ordo"
        ))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("[blob_private_not_served]") && err.contains("[blob_inline_not_served]"),
        "{err}"
    );
    assert_eq!(out.status.code(), Some(0), "{err}");
}
