//! The SQL each scalar type becomes, pinned for every one of them.
//!
//! A cast is chosen from a [`ScalarTy`], and a wrong one is no compile
//! error: Postgres raises it on a row, or converts in silence. The table is
//! written out, not derived, so a changed answer fails here by name.
//! `every_scalar_type_is_in_the_table` makes a new type write its own row.

use ordo_plan::{doc_contains, doc_read};
use ordo_syntax::decl::ScalarTy;
use ordo_syntax::parse_program;
use ordo_syntax::token::DurationUnit;

struct Row {
    ty: ScalarTy,
    /// The column a field of it is stored in, and the type a value a peer
    /// served is cast to.
    sql: &'static str,
    /// A path into a document read as it: the JSON type asked for and the
    /// cast. `None` when no path is read as it, so the raw value stands.
    read: Option<(&'static str, &'static str)>,
    /// The cast on the right side of `contains`.
    contains: &'static str,
}

const fn row(
    ty: ScalarTy,
    sql: &'static str,
    read: Option<(&'static str, &'static str)>,
    contains: &'static str,
) -> Row {
    Row {
        ty,
        sql,
        read,
        contains,
    }
}

const TABLE: &[Row] = &[
    row(ScalarTy::Text, "text", Some(("string", "")), "::text"),
    row(
        ScalarTy::Int,
        "bigint",
        Some(("number", "::numeric")),
        "::numeric",
    ),
    row(ScalarTy::Money(0), "bigint", None, "::numeric"),
    row(ScalarTy::Money(2), "bigint", None, "::numeric"),
    row(
        ScalarTy::Decimal(0),
        "numeric(1000, 0)",
        Some(("number", "::numeric")),
        "::numeric",
    ),
    row(
        ScalarTy::Decimal(4),
        "numeric(1000, 4)",
        Some(("number", "::numeric")),
        "::numeric",
    ),
    row(
        ScalarTy::Bool,
        "boolean",
        Some(("boolean", "::boolean")),
        "::boolean",
    ),
    row(ScalarTy::Date, "date", None, "::numeric"),
    row(ScalarTy::Datetime, "timestamptz", None, "::numeric"),
    row(
        ScalarTy::Duration(DurationUnit::Ms),
        "bigint",
        None,
        "::numeric",
    ),
    row(ScalarTy::Id, "text", None, "::numeric"),
    row(ScalarTy::Blob, "text", None, "::numeric"),
    row(ScalarTy::Uri, "text", None, "::numeric"),
    row(ScalarTy::Json, "jsonb", None, "::numeric"),
];

#[test]
fn every_scalar_type_is_in_the_table() {
    for t in ScalarTy::ALL {
        assert!(
            TABLE.iter().any(|r| r.ty.as_str() == t.as_str()),
            "`{}` has no row: say what SQL it becomes",
            t.as_str()
        );
    }
}

#[test]
fn every_scalar_type_keeps_its_sql_type() {
    for r in TABLE {
        let spelled = r.ty.spelled();
        assert_eq!(r.ty.sql_type(), r.sql, "{spelled}");
        let src = format!("entity things {{\n  f: {spelled}?\n}}\n");
        let p = parse_program(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        let schema = ordo_schema::build(&p).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        let f = schema.entity("things").unwrap().field("f").unwrap();
        assert_eq!(ordo_schema::ddl::column_ty(f), r.sql, "{spelled}");
    }
}

#[test]
fn every_scalar_type_keeps_its_cast_out_of_a_document() {
    for r in TABLE {
        let spelled = r.ty.spelled();
        let want = match r.read {
            Some((json, cast)) => {
                format!("(CASE WHEN jsonb_typeof(d) = '{json}' THEN (d #>> '{{}}'){cast} END)")
            }
            None => "d".to_string(),
        };
        assert_eq!(doc_read("d", r.ty), want, "{spelled}");
        let string_arm = if r.contains == "::text" {
            " WHEN 'string' THEN strpos(d #>> '{}', r) > 0"
        } else {
            ""
        };
        assert_eq!(
            doc_contains("d", "r", r.ty),
            format!(
                "COALESCE(CASE jsonb_typeof(d) WHEN 'array' THEN d @> jsonb_build_array((r){})\
                 {string_arm} ELSE false END, false)",
                r.contains
            ),
            "{spelled}"
        );
    }
}
