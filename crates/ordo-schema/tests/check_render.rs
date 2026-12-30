//! Row invariants and backfill mappings (`ordo_schema::check`): the SQL a
//! condition or an expression renders to, and every refusal by its code.
//!
//! These assert on the rendering directly, without the conformance
//! database, which `ordo-conformance`'s `check_invariants.rs` runs the
//! constraints through.

use ordo_schema::check::{
    build_checks, field_type, mapping_type, render_condition, render_mapping, text_bound_checks,
    Family, MapTy,
};
use ordo_schema::{build, Field, Schema};
use ordo_syntax::{parse_condition, parse_expr, parse_program};

const FIELDS: &str = "entity t {
  name: text
  other: text
  n: int
  m: int
  price: money(2)
  cents: money(0)
  ratio: decimal(3)
  secret: text sealed
  doc: json
  due: date
  at: datetime
  flag: bool
}";

fn schema_of(src: &str) -> Schema {
    build(&parse_program(src).expect("parses")).expect("builds")
}

fn fields() -> Vec<Field> {
    schema_of(FIELDS).entity("t").unwrap().fields.clone()
}

fn cond(src: &str) -> Result<String, (&'static str, String)> {
    render_condition("t", &fields(), &parse_condition(src).expect("parses"))
        .map_err(|e| (e.code, e.message))
}

fn map(src: &str) -> Result<String, (&'static str, String)> {
    render_mapping("t", &fields(), &parse_expr(src).expect("parses"))
        .map_err(|e| (e.code, e.message))
}

fn refused(r: Result<String, (&'static str, String)>) -> (&'static str, String) {
    r.expect_err("expected a refusal")
}

fn check_code(clause: &str) -> &'static str {
    let src = FIELDS.replace("\n}", &format!("\n  check {clause}\n}}"));
    build(&parse_program(&src).expect("parses"))
        .expect_err("expected a schema error")
        .code
}

// ── the conditions a row can hold ────────────────────────────────────────

#[test]
fn comparisons_render_as_the_total_forms_so_a_null_never_passes() {
    assert_eq!(
        cond("n == m").unwrap(),
        "(\"n\" IS NOT DISTINCT FROM \"m\")"
    );
    assert_eq!(cond("n != 3").unwrap(), "(\"n\" IS DISTINCT FROM 3)");
    for (src, sym) in [
        ("n < 3", "<"),
        ("n <= 3", "<="),
        ("n > 3", ">"),
        ("n >= 3", ">="),
    ] {
        assert_eq!(
            cond(src).unwrap(),
            format!("COALESCE(\"n\" {sym} 3, false)"),
            "{src}"
        );
    }
}

#[test]
fn membership_and_connectives_render_with_their_own_grouping() {
    assert_eq!(
        cond("n in (1, 2, 3)").unwrap(),
        "COALESCE(\"n\" IN (1, 2, 3), false)"
    );
    assert_eq!(
        cond("n > 1 and m > 2").unwrap(),
        "(COALESCE(\"n\" > 1, false) AND COALESCE(\"m\" > 2, false))"
    );
    assert_eq!(
        cond("n > 1 or m > 2").unwrap(),
        "(COALESCE(\"n\" > 1, false) OR COALESCE(\"m\" > 2, false))"
    );
    assert_eq!(
        cond("not (n > 1)").unwrap(),
        "(NOT COALESCE(\"n\" > 1, false))"
    );
    assert_eq!(cond("flag").unwrap(), "(\"flag\" IS TRUE)");
}

#[test]
fn text_conditions_treat_the_right_side_as_a_value_never_a_pattern() {
    assert_eq!(
        cond("name contains \"a%b\"").unwrap(),
        "(strpos(\"name\", 'a%b') > 0)"
    );
    assert_eq!(
        cond("name starts other").unwrap(),
        "(left(\"name\", length(\"other\")) = \"other\")"
    );
    assert_eq!(cond("name matches \"^a\"").unwrap(), "(\"name\" ~ '^a')");
}

#[test]
fn a_quote_in_a_string_is_doubled_and_null_is_null() {
    assert_eq!(
        cond("name == \"it's\"").unwrap(),
        "(\"name\" IS NOT DISTINCT FROM 'it''s')"
    );
    assert_eq!(cond("name is null").unwrap(), "(\"name\" IS NULL)");
    assert_eq!(cond("name is not null").unwrap(), "(\"name\" IS NOT NULL)");
}

#[test]
fn a_json_field_may_be_asked_only_whether_it_holds_a_document() {
    assert_eq!(cond("doc is null").unwrap(), "(\"doc\" IS NULL)");
    assert_eq!(cond("doc is not null").unwrap(), "(\"doc\" IS NOT NULL)");
    let (code, message) = refused(cond("doc == 1"));
    assert_eq!(code, "mapping_json_opaque");
    assert!(message.contains("`doc is null`"), "{message}");
}

#[test]
fn literals_render_as_the_database_spells_them() {
    assert_eq!(
        cond("due == 2026-03-04").unwrap(),
        "(\"due\" IS NOT DISTINCT FROM DATE '2026-03-04')"
    );
    assert_eq!(
        cond("at >= 2026-03-04T09:05:00Z").unwrap(),
        "COALESCE(\"at\" >= TIMESTAMPTZ '2026-03-04T09:05:00Z', false)"
    );
    assert_eq!(
        cond("flag == true").unwrap(),
        "(\"flag\" IS NOT DISTINCT FROM true)"
    );
    assert_eq!(
        cond("name == null").unwrap(),
        "(\"name\" IS NOT DISTINCT FROM NULL)"
    );
    assert_eq!(cond("n > -3").unwrap(), "COALESCE(\"n\" > (-3), false)");
    assert_eq!(
        cond("n + m * 2 > 1").unwrap(),
        "COALESCE((\"n\" + (\"m\" * 2)) > 1, false)"
    );
}

#[test]
fn money_is_read_in_major_units_and_only_where_it_has_places() {
    assert_eq!(
        cond("price <= 100.00").unwrap(),
        "COALESCE((\"price\" * 0.01) <= 100.00, false)"
    );
    // At 0 places the column is read as it is.
    assert_eq!(
        cond("cents <= 100").unwrap(),
        "COALESCE(\"cents\" <= 100, false)"
    );
}

// ── what a condition may not say ─────────────────────────────────────────

#[test]
fn a_condition_that_reads_the_clock_is_refused_as_time_dependent() {
    let (code, message) = refused(cond("at since 7d"));
    assert_eq!(code, "mapping_time_dependent");
    assert!(message.contains("uses `since`"), "{message}");
    assert!(message.contains("a correspondence rule"), "{message}");
    for clock in ["today", "now"] {
        let (code, message) = refused(cond(&format!("due < {clock}")));
        assert_eq!(code, "mapping_time_dependent", "{clock}");
        assert!(message.contains(&format!("reads `{clock}`")), "{message}");
    }
    assert_eq!(check_code("at since 7d"), "check_time_dependent");
    assert_eq!(check_code("due < today"), "check_time_dependent");
}

#[test]
fn a_condition_about_another_row_is_refused_as_beyond_the_row() {
    for src in ["name under $root", "name above $leaf"] {
        let (code, message) = refused(cond(src));
        assert_eq!(code, "mapping_beyond_row", "{src}");
        assert!(message.contains("tests tree position"), "{message}");
    }
    let (code, message) = refused(cond("name.other == 1"));
    assert_eq!(code, "mapping_beyond_row");
    assert!(message.contains("walks `name.other`"), "{message}");
    assert_eq!(check_code("name under $root"), "check_beyond_row");
    assert_eq!(check_code("name.other == 1"), "check_beyond_row");
}

#[test]
fn a_field_that_is_not_there_or_cannot_be_read_is_refused_by_name() {
    let (code, message) = refused(cond("nope == 1"));
    assert_eq!(code, "mapping_unknown_field");
    assert!(
        message.contains("names `nope`, which is not a field"),
        "{message}"
    );
    let (code, message) = refused(cond("secret == \"x\""));
    assert_eq!(code, "mapping_sealed_field");
    assert!(message.contains("sealed field `secret`"), "{message}");
    assert_eq!(check_code("nope == 1"), "check_unknown_field");
    assert_eq!(check_code("secret == \"x\""), "check_sealed_field");
    assert_eq!(check_code("doc == 1"), "json_opaque");
}

/// Rendered by the function reads and writes use (`ordo_schema::temporal`),
/// so a rule and a query agree on what a month is.
#[test]
fn a_date_moved_by_a_duration_keeps_the_unit() {
    let fields = schema_of(
        "entity t {\n  due: date\n  end: date\n  at: datetime\n  gap: duration(w)\n  \
         lag: duration(h)\n  n: int\n}",
    )
    .entity("t")
    .unwrap()
    .fields
    .clone();
    let render = |src: &str| {
        render_condition("t", &fields, &parse_condition(src).expect("parses"))
            .map_err(|e| (e.code, e.message))
    };
    for (src, sql) in [
        (
            "due <= end + 1mo",
            "(\"end\" + 1 * interval '1 month')::date",
        ),
        ("due <= end - 2w", "(\"end\" - 2 * interval '7 days')::date"),
        (
            "due <= end + gap",
            "(\"end\" + \"gap\" * interval '7 days')::date",
        ),
        (
            "at <= 2026-01-01T00:00:00Z + 90m",
            "((TIMESTAMPTZ '2026-01-01T00:00:00Z' AT TIME ZONE 'UTC' + 90 * interval '1 minute') \
             AT TIME ZONE 'UTC')",
        ),
        ("end - due <= 7", "(\"end\" - \"due\")::bigint <= 7"),
    ] {
        let got = render(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        assert!(got.contains(sql), "{src}: {got}");
    }
    for (src, says) in [
        ("due <= end + 12h", "not a whole number of days"),
        ("gap <= lag", "different units"),
        ("end - due <= gap", "different units"),
        ("due <= gap", "does not compare with"),
        ("due + end == due", "takes a duration"),
    ] {
        let (code, message) = refused(render(src));
        assert_eq!(code, "mapping_unsupported", "{src}");
        assert!(message.contains(says), "{src}: {message}");
    }
}

#[test]
fn a_check_refuses_division_durations_parameters_functions_and_cond() {
    assert_eq!(check_code("n / m > 1"), "check_unsupported");
    assert_eq!(check_code("n > 5d"), "check_unsupported");
    assert_eq!(check_code("n > $limit"), "check_unsupported");
    assert_eq!(check_code("length(name) > 1"), "check_unsupported");
    assert_eq!(check_code("cond(n > 1 -> 1, 0) == 1"), "check_unsupported");
    let (code, message) = refused(cond("n / m > 1"));
    assert_eq!(code, "mapping_unsupported");
    assert!(message.contains("divides"), "{message}");
    let (_, message) = refused(cond("n > $limit"));
    assert!(message.contains("reads `$limit`"), "{message}");
    let (_, message) = refused(cond("n > 5d"));
    assert!(message.contains("duration literal"), "{message}");
    let src = FIELDS.replace("\n}", "\n  check length(name) > 1\n}");
    let message = build(&parse_program(&src).unwrap()).unwrap_err().message;
    assert!(message.contains("calls `length()`"), "{message}");
    let (_, message) = refused(cond("cond(n > 1 -> 1, 0) == 1"));
    assert!(message.contains("uses `cond(…)`"), "{message}");
}

// ── the constraint name carries the condition ────────────────────────────

fn checks_of(src: &str) -> Vec<(String, String)> {
    schema_of(src)
        .entity("t")
        .unwrap()
        .checks
        .iter()
        .map(|c| (c.name.clone(), c.source.clone()))
        .collect()
}

#[test]
fn a_check_names_its_constraint_with_the_condensed_source() {
    let got = checks_of(
        "entity t {
  n: int
  m: int
  check n <= m
  check n in (1, 2) or m != 0
}",
    );
    assert_eq!(got[0], ("t$chk0$n<=m".to_string(), "n<=m".to_string()));
    assert_eq!(got[1].0, "t$chk1$n in (1,2) or m!=0");
}

#[test]
fn the_condensed_source_spells_every_form_a_check_may_hold() {
    let got = checks_of(
        "entity t {
  name: text
  n: int
  due: date
  at: datetime
  price: money(2)
  flag: bool
  check name contains \"a\"
  check name is not null
  check due >= 2026-01-02
  check at >= 2026-01-02T03:04:00Z
  check price <= 9.50
  check n >= -1
  check flag
  check not (n > 1)
  check name == null or flag == false
}",
    );
    let sources: Vec<&str> = got.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(
        sources,
        [
            "name contains \"a\"",
            "name is not null",
            "due>=2026-01-02",
            "at>=2026-01-02T03:04",
            "price<=9.50",
            "n>=-1",
            "flag",
            "not (n>1)",
            "name==null or flag==false",
        ]
    );
}

#[test]
fn a_long_condition_is_cut_to_the_63_byte_identifier_limit() {
    let got = checks_of(
        "entity t {
  nameThatIsQuiteLongIndeedYes: int
  otherNameThatIsLongerStill: int
  check nameThatIsQuiteLongIndeedYes <= otherNameThatIsLongerStill
  check otherNameThatIsLongerStill >= nameThatIsQuiteLongIndeedYes
}",
    );
    assert_eq!(got[0].0.len(), 63);
    assert!(got[0]
        .0
        .starts_with("t$chk0$nameThatIsQuiteLongIndeedYes<="));
    // The prefix is the identity: the cut never makes two names one.
    assert!(got[1].0.starts_with("t$chk1$"));
    assert_ne!(got[0].0, got[1].0);
}

#[test]
fn a_text_bound_is_one_check_per_open_text_field_and_none_for_a_sealed_one() {
    let s = schema_of(
        "entity t {
  title: text(64)
  note: text
  secret: text(8) sealed
  n: int
}",
    );
    let rules = text_bound_checks("t", &s.entity("t").unwrap().fields);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "t$len$title<=64");
    assert_eq!(rules[0].source, "length(title) <= 64");
    assert_eq!(
        rules[0].sql,
        "(\"title\" IS NULL OR char_length(\"title\") <= 64)"
    );
}

#[test]
fn a_text_bound_name_is_cut_to_the_identifier_limit() {
    let long = "aFieldWithANameThatRunsOnAndOnPastTheLimitForNamesInPostgres";
    let s = schema_of(&format!("entity t {{\n  {long}: text(5)\n}}"));
    let rules = text_bound_checks("t", &s.entity("t").unwrap().fields);
    assert_eq!(rules[0].name.len(), 63);
    assert!(rules[0].name.starts_with("t$len$aFieldWith"));
    assert_eq!(rules[0].source, format!("length({long}) <= 5"));
}

#[test]
fn build_checks_numbers_each_clause_in_order() {
    let program = parse_program(
        "entity t {
  n: int
  check n > 0
  check n < 9
}",
    )
    .unwrap();
    let decls = &program.entities[0].checks;
    let f = schema_of("entity t { n: int }")
        .entity("t")
        .unwrap()
        .fields
        .clone();
    let rules = build_checks("t", &f, decls).unwrap();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].sql, "COALESCE(\"n\" > 0, false)");
    assert_eq!(rules[1].name, "t$chk1$n<9");
}

// ── a backfill's forward mapping ─────────────────────────────────────────

#[test]
fn text_functions_and_plus_over_text_render_in_a_mapping() {
    assert_eq!(map("lower(name)").unwrap(), "lower(\"name\")");
    assert_eq!(map("trim(name)").unwrap(), "btrim(\"name\")");
    assert_eq!(
        map("length(name)").unwrap(),
        "char_length(\"name\")::bigint"
    );
    assert_eq!(
        map("coalesce(name, \"-\")").unwrap(),
        "coalesce(\"name\", '-')"
    );
    assert_eq!(map("text(n)").unwrap(), "(\"n\")::text");
    assert_eq!(
        map("name + \" \" + other").unwrap(),
        "((((\"name\")::text || (' ')::text))::text || (\"other\")::text)"
    );
    // Plus over numbers stays a sum.
    assert_eq!(map("n + m").unwrap(), "(\"n\" + \"m\")");
    assert_eq!(map("n - m").unwrap(), "(\"n\" - \"m\")");
}

#[test]
fn before_and_after_cut_at_the_first_separator_and_are_null_without_one() {
    let before = map("before(name, \"@\")").unwrap();
    assert_eq!(before, ordo_schema::check::before_sql("\"name\"", "'@'"));
    assert!(before.contains("strpos(\"name\", '@') > 0"), "{before}");
    let after = map("after(name, \"@\")").unwrap();
    assert_eq!(after, ordo_schema::check::after_sql("\"name\"", "'@'"));
    assert!(after.contains("length('@')"), "{after}");
}

#[test]
fn conversions_render_as_null_where_the_value_does_not_convert() {
    assert!(map("int(name)").unwrap().contains("~ '^[+-]?[0-9]{1,18}$'"));
    // An int already is one; it passes through.
    assert_eq!(map("int(n)").unwrap(), "\"n\"");
    assert!(map("bool(name)").unwrap().contains("WHEN 'true' THEN true"));
    assert!(map("datetime(name)").unwrap().contains("pg_input_is_valid"));
    let iso = map("date(name)").unwrap();
    assert!(
        iso.contains("([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})"),
        "{iso}"
    );
    let dmy = map("date(name, \"DD/MM/YYYY\")").unwrap();
    assert!(
        dmy.contains("([0-9]{1,2})/([0-9]{1,2})/([0-9]{4})"),
        "{dmy}"
    );
    assert!(
        dmy.contains("m[3] || '-' || lpad(m[2], 2, '0') || '-' || lpad(m[1], 2, '0')"),
        "{dmy}"
    );
    let dotted = map("date(name, \"DD.MM.YYYY\")").unwrap();
    assert!(
        dotted.contains("\\.") && dotted.contains("([0-9]{4})"),
        "{dotted}"
    );
    assert_eq!(
        map("round(ratio, 2)").unwrap(),
        "round((\"ratio\")::numeric, 2)"
    );
}

#[test]
fn a_mapping_refuses_a_conversion_it_would_have_to_round_for() {
    let (code, message) = refused(map("int(ratio)"));
    assert_eq!(code, "mapping_unsupported");
    assert!(
        message.contains("calls `int()` on a value that is not text"),
        "{message}"
    );
    assert!(message.contains("write `round(x, 0)`"), "{message}");
    let (_, message) = refused(map("round(ratio, 31)"));
    assert!(message.contains("a whole number from 0 to 30"), "{message}");
    let (_, message) = refused(map("round(ratio, n)"));
    assert!(message.contains("a whole number from 0 to 30"), "{message}");
}

#[test]
fn a_mapping_refuses_a_date_format_it_does_not_read() {
    let (code, message) = refused(map("date(name, n)"));
    assert_eq!(code, "mapping_unsupported");
    assert!(
        message.contains("a format that is not a string"),
        "{message}"
    );
    for bad in [
        "YYYYMMDD",
        "YYYY-YYYY-DD",
        "YYYY-MM",
        "YY-MM-DD",
        "YYYY-MM/DD",
    ] {
        let (code, message) = refused(map(&format!("date(name, \"{bad}\")")));
        assert_eq!(code, "mapping_unsupported", "{bad}");
        assert!(
            message.contains(&format!("`{bad}` is not a date format Ordo reads")),
            "{bad}: {message}"
        );
    }
}

#[test]
fn a_mapping_names_the_functions_it_takes_when_asked_for_another() {
    let (code, message) = refused(map("abs(n)"));
    assert_eq!(code, "mapping_unsupported");
    assert!(message.contains("calls `abs()`"), "{message}");
    assert!(
        message.contains("`lower`, `trim`, `length`, `coalesce`"),
        "{message}"
    );
    // A function with the wrong number of arguments is not the one named.
    let (_, message) = refused(map("floor(n)"));
    assert!(message.contains("calls `floor()`"), "{message}");
}

#[test]
fn a_mapping_refuses_what_a_check_refuses_under_its_own_names() {
    for (src, code) in [
        ("other.name", "mapping_beyond_row"),
        ("nope", "mapping_unknown_field"),
        ("secret", "mapping_sealed_field"),
        ("doc", "mapping_json_opaque"),
        ("n / m", "mapping_unsupported"),
    ] {
        let (got, message) = refused(map(src));
        assert_eq!(got, code, "{src}");
        assert!(!message.contains("CHECK constraint"), "{src}: {message}");
    }
    assert_eq!(refused(map("today")).0, "mapping_time_dependent");
}

// ── what a mapping gives ─────────────────────────────────────────────────

fn ty(src: &str) -> Option<MapTy> {
    mapping_type(&fields(), &parse_expr(src).expect("parses"))
}

fn is(family: Family, places: Option<u32>) -> Option<MapTy> {
    Some(MapTy { family, places })
}

#[test]
fn the_kind_a_mapping_gives_follows_its_fields_literals_and_functions() {
    assert_eq!(ty("name"), is(Family::Text, None));
    assert_eq!(ty("n"), is(Family::Number, Some(0)));
    assert_eq!(ty("price"), is(Family::Number, Some(2)));
    assert_eq!(ty("ratio"), is(Family::Number, Some(3)));
    assert_eq!(ty("flag"), is(Family::Bool, None));
    assert_eq!(ty("due"), is(Family::Date, None));
    assert_eq!(ty("at"), is(Family::Datetime, None));
    assert_eq!(ty("7"), is(Family::Number, Some(0)));
    assert_eq!(ty("1.250"), is(Family::Number, Some(3)));
    assert_eq!(ty("\"x\""), is(Family::Text, None));
    assert_eq!(ty("true"), is(Family::Bool, None));
    assert_eq!(ty("2026-01-02"), is(Family::Date, None));
    assert_eq!(ty("2026-01-02T03:04:00Z"), is(Family::Datetime, None));
    assert_eq!(ty("-n"), is(Family::Number, Some(0)));
}

#[test]
fn arithmetic_keeps_the_places_a_sum_or_a_product_would_have() {
    assert_eq!(ty("price + n"), is(Family::Number, Some(2)));
    assert_eq!(ty("price * ratio"), is(Family::Number, Some(5)));
    assert_eq!(ty("name + n"), is(Family::Text, None));
    assert_eq!(ty("n + name"), is(Family::Text, None));
    // A bool in arithmetic, or a division, has no kind to tell.
    assert_eq!(ty("flag - n"), None);
    assert_eq!(ty("nope + 1"), None);
}

#[test]
fn a_function_gives_the_kind_it_converts_to() {
    for f in [
        "lower(name)",
        "trim(name)",
        "text(n)",
        "before(name, \"@\")",
        "after(name, \"@\")",
    ] {
        assert_eq!(ty(f), is(Family::Text, None), "{f}");
    }
    assert_eq!(ty("length(name)"), is(Family::Number, Some(0)));
    assert_eq!(ty("int(name)"), is(Family::Number, Some(0)));
    assert_eq!(ty("bool(name)"), is(Family::Bool, None));
    assert_eq!(ty("date(name)"), is(Family::Date, None));
    assert_eq!(ty("datetime(name)"), is(Family::Datetime, None));
    assert_eq!(ty("round(ratio, 2)"), is(Family::Number, Some(2)));
    assert_eq!(ty("round(ratio, n)"), None);
    assert_eq!(ty("coalesce(nope, price)"), is(Family::Number, Some(2)));
    assert_eq!(ty("abs(n)"), None);
    // A path through another entity, a null and a param have no kind.
    assert_eq!(ty("a.b"), None);
    assert_eq!(ty("null"), None);
}

#[test]
fn a_field_kind_is_none_for_a_sealed_field_a_document_and_a_file() {
    let s = schema_of(
        "entity t {
  secret: text sealed
  doc: json
  file: blob?
  link: id?
  site: uri?
  span: duration(h)?
}",
    );
    let f = |n: &str| field_type(s.entity("t").unwrap().field(n).unwrap());
    assert_eq!(f("secret"), None);
    assert_eq!(f("doc"), None);
    assert_eq!(f("file"), None);
    assert_eq!(f("span"), None);
    assert_eq!(f("link"), is(Family::Text, None));
    assert_eq!(f("site"), is(Family::Text, None));
}

#[test]
fn a_ref_reads_as_text_and_a_family_has_words_for_a_message() {
    let s = schema_of("entity a { x: int }\nentity b {\n  owner -> a\n}");
    assert_eq!(
        field_type(s.entity("b").unwrap().field("owner").unwrap()),
        is(Family::Text, None)
    );
    assert_eq!(Family::Text.as_str(), "text");
    assert_eq!(Family::Number.as_str(), "a number");
    assert_eq!(Family::Bool.as_str(), "a bool");
    assert_eq!(Family::Date.as_str(), "a date");
    assert_eq!(Family::Datetime.as_str(), "a datetime");
}
