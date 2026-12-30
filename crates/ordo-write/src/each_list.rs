//! **`$list each ->` at the call** (DL §3; `docs/plan-each-list-parameter.md`
//! §4.8): which statements one call runs, and with which values.
//!
//! A write op is planned at each call, after its parameters are bound. So a
//! list needs no plan of its own: [`passes`] answers the op's statements in
//! passes, the once-statements first and then each block once per element,
//! with that element's fields bound as the parameters they are
//! (`lines.qty`). `Fixture::run_write_body` plans and runs the passes in
//! order, inside the one command group and the one transaction of the call.
//!
//! The list rides the call as a JSON document the door has already checked
//! element by element (`ordo_api::bind`). A caller that is not the door
//! meets the checks here as refusals, never as a wrong value written. No
//! refusal here carries a value: one may be bound for a sealed field.

use ordo_syntax::decl::{OpDecl, ParamDecl, ScalarTy, WriteStmt};
use ordo_syntax::{element_param, Expr, Span};
use serde_json::Value;

/// A run of statements planned and run together: the op's once-statements,
/// or one element's turn through one block.
pub(crate) struct Pass<'a> {
    pub stmts: Vec<&'a WriteStmt>,
    /// Every parameter in scope, the element's fields included.
    pub params: Vec<(String, Expr)>,
    /// The element, for a refusal to name: the list, and its place from 0.
    pub element: Option<(String, usize)>,
}

impl Pass<'_> {
    /// `fail`, saying which element it was raised for.
    pub(crate) fn placed(&self, fail: crate::write::WriteFail) -> crate::write::WriteFail {
        match &self.element {
            Some((list, i)) => fail.for_element(list, *i),
            None => fail,
        }
    }
}

/// The passes one call of `op` makes over `stmts`. `params` are the call's
/// bound parameters, a list as the JSON text it rides in.
pub(crate) fn passes<'a>(
    op: &OpDecl,
    stmts: &'a [WriteStmt],
    mut params: Vec<(String, Expr)>,
) -> Result<Vec<Pass<'a>>, String> {
    if op.params.iter().all(|p| p.list.is_none()) {
        return Ok(vec![Pass {
            stmts: stmts.iter().collect(),
            params,
            element: None,
        }]);
    }
    // Out of the environment and into elements: nothing reads a list whole.
    let mut lists: Vec<(&ParamDecl, Vec<Value>)> = Vec::new();
    for p in op.params.iter().filter(|p| p.list.is_some()) {
        let name = &p.name.name;
        let at = params
            .iter()
            .position(|(n, _)| n == name)
            .ok_or_else(|| format!("missing_param: missing required parameter `{name}`"))?;
        let items = match params.remove(at).1 {
            Expr::StrLit { value, .. } => serde_json::from_str::<Vec<Value>>(&value).ok(),
            _ => None,
        };
        let items = items.ok_or_else(|| {
            format!("invalid_param: parameter `{name}` must be an array of objects")
        })?;
        lists.push((p, items));
    }

    let mut out = Vec::new();
    let mut rest = stmts;
    while let Some(first) = rest.first() {
        let each = first.each();
        let n = rest.iter().take_while(|s| s.each() == each).count();
        let (block, after) = rest.split_at(n);
        rest = after;
        let Some(each) = each else {
            out.push(Pass {
                stmts: block.iter().collect(),
                params: params.clone(),
                element: None,
            });
            continue;
        };
        let list = &each.list.name;
        let (decl, items) = lists
            .iter()
            .find(|(p, _)| p.name.name == *list)
            .ok_or_else(|| format!("internal: a block runs over `${list}`, which is no list"))?;
        for (i, item) in items.iter().enumerate() {
            let mut params = params.clone();
            params.extend(element(decl, i, item)?);
            out.push(Pass {
                stmts: block.iter().collect(),
                params,
                element: Some((list.clone(), i)),
            });
        }
    }
    Ok(out)
}

/// One element's fields as bound parameters.
fn element(list: &ParamDecl, i: usize, item: &Value) -> Result<Vec<(String, Expr)>, String> {
    let name = &list.name.name;
    let Some(item) = item.as_object() else {
        return Err(format!(
            "invalid_param: parameter `{name}[{i}]` must be an object"
        ));
    };
    let mut out = Vec::new();
    for f in list.list.iter().flat_map(|l| &l.fields) {
        let field = &f.name.name;
        let value = match (item.get(field).filter(|v| !v.is_null()), &f.default) {
            (Some(v), _) => literal(v, f.ty, list.span).ok_or_else(|| {
                format!(
                    "invalid_param: parameter `{name}[{i}].{field}` must be `{}`",
                    f.ty.spelled()
                )
            })?,
            (None, Some(d)) => ordo_sema::fold_neg_lit(d),
            (None, None) => {
                return Err(format!(
                    "missing_param: missing required parameter `{name}[{i}].{field}`"
                ))
            }
        };
        // In the declared unit, as any parameter's value is bound. The text
        // is this module's own: the binder's repeats the value.
        let value = ordo_sema::param_literal(&value, f.ty).map_err(|_| {
            format!(
                "invalid_param: parameter `{name}[{i}].{field}` has no exact value in `{}`",
                f.ty.spelled()
            )
        })?;
        out.push((element_param(name, field), value));
    }
    Ok(out)
}

/// A wire value as the literal a write takes, in the units a caller writes:
/// the binder converts money at its places, as for any parameter. `None`
/// when it is not one of the type's, which the door has refused already.
fn literal(v: &Value, ty: ScalarTy, span: Span) -> Option<Expr> {
    let text = match v {
        Value::String(s) if !matches!(ty, ScalarTy::Int | ScalarTy::Bool) => s.clone(),
        Value::Number(n) if ty == ScalarTy::Int && n.is_i64() => n.to_string(),
        Value::Bool(b) if ty == ScalarTy::Bool => b.to_string(),
        _ => return None,
    };
    match ty {
        // Money rides in major units and `row_value` reads the minor units
        // a column holds, so it is read as the decimal it is written as.
        ScalarTy::Money(p) | ScalarTy::Decimal(p) => {
            crate::routine::row_value(Some(text), ScalarTy::Decimal(p), span).ok()
        }
        ScalarTy::Duration(_) => {
            let at = text.find(|c: char| !c.is_ascii_digit())?;
            Some(Expr::DurationLit {
                n: text[..at].parse().ok()?,
                unit: ordo_syntax::token::DurationUnit::parse(&text[at..])?,
                span,
            })
        }
        ScalarTy::Blob | ScalarTy::Json => None,
        ty => crate::routine::row_value(Some(text), ty, span).ok(),
    }
    .map(|e| ordo_sema::fold_neg_lit(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordo_syntax::decl::OpBody;

    fn run(src: &str, lists: &[(&str, &str)]) -> Result<Vec<String>, String> {
        let p = ordo_syntax::parse_program(src).expect("parses");
        let op = &p.ops[0];
        let OpBody::Write(stmts) = &op.body else {
            panic!("a write op")
        };
        let span = Span::new(0, 0, 1, 1);
        let params = lists
            .iter()
            .map(|(n, v)| {
                let value = (*v).to_string();
                ((*n).to_string(), Expr::StrLit { value, span })
            })
            .collect();
        Ok(passes(op, stmts, params)?
            .iter()
            .map(|p| {
                let at = p.element.as_ref().map(|(l, i)| format!("{l}[{i}]"));
                format!("{}x{}", at.unwrap_or("once".into()), p.stmts.len())
            })
            .collect())
    }

    const OP: &str = "op x($a: list of { n: int }, $b: list of { t: text = \"-\" }) =\n  \
         set t { n: 0 }\n  $a each ->\n    set t { n: $a.n }\n    set t { n: $a.n }\n  \
         $b each -> set u { t: $b.t }\n";

    #[test]
    fn what_runs_once_comes_first_then_each_block_in_order() {
        let got = run(OP, &[("a", "[{\"n\":1},{\"n\":-2}]"), ("b", "[{}]")]).unwrap();
        assert_eq!(got, ["oncex1", "a[0]x2", "a[1]x2", "b[0]x1"]);
        let got = run(OP, &[("a", "[]"), ("b", "[]")]).unwrap();
        assert_eq!(got, ["oncex1"], "an empty list runs its block 0 times");
    }

    #[test]
    fn a_value_the_door_would_refuse_is_refused_without_repeating_it() {
        for (a, says) in [
            ("7", "invalid_param: parameter `a`"),
            ("[7]", "invalid_param: parameter `a[0]`"),
            (
                "[{\"n\":1},{}]",
                "missing_param: missing required parameter `a[1].n`",
            ),
            ("[{\"n\":\"hush\"}]", "invalid_param: parameter `a[0].n`"),
        ] {
            let e = run(OP, &[("a", a), ("b", "[]")]).unwrap_err();
            assert!(e.starts_with(says), "{a}: {e}");
            assert!(!e.contains("hush"), "{e}");
        }
    }

    #[test]
    fn a_duration_is_counted_in_the_unit_the_list_declares() {
        let p = ordo_syntax::parse_program(
            "op x($a: list of { w: duration(ms) = 1d }) =\n  $a each -> set t { w: $a.w }\n",
        )
        .expect("parses");
        let of = |item| element(&p.ops[0].params[0], 0, &item);
        for (item, ms) in [
            (serde_json::json!({}), 86_400_000),
            (serde_json::json!({"w": "2h"}), 7_200_000),
        ] {
            let got = of(item).expect("a whole count of ms");
            let unit = ordo_syntax::token::DurationUnit::Ms;
            assert!(
                matches!(&got[0].1, Expr::DurationLit { n, unit: u, .. } if *n == ms && *u == unit),
                "{got:?}"
            );
        }
        let e = of(serde_json::json!({"w": "7mo"})).unwrap_err();
        assert!(e.starts_with("invalid_param: parameter `a[0].w`"), "{e}");
        assert!(!e.contains("7mo"), "{e}");
    }

    #[test]
    fn every_element_type_becomes_its_own_literal() {
        let sp = Span::new(0, 0, 1, 1);
        let of = |v: Value, ty| literal(&v, ty, sp).expect("a value of the type");
        use serde_json::json;
        assert!(
            matches!(of(json!("a\"b"), ScalarTy::Text), Expr::StrLit { value, .. } if value == "a\"b")
        );
        assert!(matches!(
            of(json!(-3), ScalarTy::Int),
            Expr::IntLit { value: -3, .. }
        ));
        assert!(matches!(
            of(json!(true), ScalarTy::Bool),
            Expr::BoolLit { value: true, .. }
        ));
        assert!(
            matches!(of(json!("29.90"), ScalarTy::Money(2)), Expr::DecimalLit { digits, .. } if digits == "29.90")
        );
        assert!(matches!(
            of(json!("2026-05-01"), ScalarTy::Date),
            Expr::DateLit { d: 1, .. }
        ));
        assert!(matches!(
            of(json!("2026-05-01T08:00:00Z"), ScalarTy::Datetime),
            Expr::DatetimeLit { hh: 8, .. }
        ));
        let days = ScalarTy::Duration(ordo_syntax::token::DurationUnit::parse("d").unwrap());
        assert!(matches!(
            of(json!("90d"), days),
            Expr::DurationLit { n: 90, .. }
        ));
        assert!(literal(&json!(1.5), ScalarTy::Int, sp).is_none());
        assert!(
            literal(&json!("1"), ScalarTy::Int, sp).is_none(),
            "a string is no int"
        );
    }
}
