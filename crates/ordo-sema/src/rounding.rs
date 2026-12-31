//! What an `implicit_rounding` refusal says: what made the value a `decimal`,
//! and how to write the conversion. One text for every slot that refuses one.

use ordo_syntax::{BinOp, Expr, ScalarTy, Span, DIVISION_SCALE};

use crate::ir::BExpr;

/// What made a value a `decimal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecimalFrom {
    /// A product, and the most places it can have where they are known.
    Product(Option<u8>),
    Division,
    Average,
    /// A money times a money ([`money_degree`]).
    Moneys,
    /// A field or a parameter as written (`rate`, `$rate`), and its places.
    Named(String, u8),
    /// `round(x, n)`: still a decimal, of `n` places.
    Rounded(u8),
    /// A value no one part of which can be named.
    Value,
}

/// The refusal of a decimal in `slot`.
pub fn message(from: &DecimalFrom, slot: ScalarTy) -> String {
    let why = match from {
        // Its places may fit. What it counts is not money (ruled 2026-10-05).
        DecimalFrom::Moneys => {
            return format!(
                "a money times a money is a plain number, so it does not land in `{}` on its \
                 own, whatever its places. Write `round(x, {})` to store it",
                slot.spelled(),
                slot.places().unwrap_or(0),
            )
        }
        DecimalFrom::Product(Some(p @ 1..)) => {
            format!("a product keeps every place, here up to {p}")
        }
        DecimalFrom::Product(_) => "a product of two amounts is a `decimal`".into(),
        DecimalFrom::Division => {
            format!("a division is a `decimal` with up to {DIVISION_SCALE} places")
        }
        DecimalFrom::Average => {
            format!("`avg` is a `decimal` with up to {DIVISION_SCALE} places")
        }
        DecimalFrom::Named(name, p) => format!("`{name}` is a `decimal({p})`"),
        DecimalFrom::Rounded(p) => format!("`round(x, {p})` is a `decimal({p})`"),
        DecimalFrom::Value => "this value is a `decimal`".into(),
    };
    let split = match from {
        DecimalFrom::Division => {
            ". If the parts must sum back to a total, that is `allocate`, not division"
        }
        _ => "",
    };
    format!(
        "{why}, so it does not land in `{}` on its own: nothing rounds implicitly. Say how it \
         converts: `round(x, {})`, `floor(x)` or `ceil(x)`{split}",
        slot.spelled(),
        slot.places().unwrap_or(0),
    )
}

/// How many moneys `e` multiplies together: 1 for an amount, 2 for the square
/// of one, 0 for a number and for what the author converted (`round(x, 2)`).
pub fn money_degree(e: &Expr, is_money: &dyn Fn(&Expr) -> bool) -> i32 {
    let of = |x: &Expr| money_degree(x, is_money);
    match e {
        Expr::Neg { expr, .. } => of(expr),
        Expr::Binary { op, lhs, rhs, .. } => match op {
            BinOp::Mul => of(lhs).saturating_add(of(rhs)),
            BinOp::Div => of(lhs).saturating_sub(of(rhs)),
            BinOp::Add | BinOp::Sub => of(lhs).max(of(rhs)),
        },
        Expr::FnCall { name, args, .. } => match name.name.as_str() {
            "least" | "greatest" | "coalesce" | "mod" | "abs" => {
                args.iter().map(of).max().unwrap_or(0)
            }
            _ => 0,
        },
        Expr::Cond { arms, else_, .. } => {
            arms.iter().map(|a| of(&a.value)).fold(of(else_), i32::max)
        }
        _ => i32::from(is_money(e)),
    }
}

/// What made `e` a decimal. A division inside a product is the division: it
/// is what has no end.
pub(crate) fn decimal_from(e: &BExpr) -> DecimalFrom {
    find(e).unwrap_or(DecimalFrom::Value)
}

fn find(e: &BExpr) -> Option<DecimalFrom> {
    let places = match e.ty() {
        ScalarTy::Decimal(p) => p,
        // A choice takes its first side's type, whatever the other is.
        ScalarTy::Money(_) => 0,
        _ => return None,
    };
    match e {
        BExpr::Binary { op, lhs, rhs, .. } => match op {
            BinOp::Div => Some(DecimalFrom::Division),
            // A money read in major units: the binder's own product.
            BinOp::Mul if is_unit(rhs) => find(lhs),
            BinOp::Mul => [lhs, rhs]
                .into_iter()
                .filter_map(|s| find(s))
                .find(|f| matches!(f, DecimalFrom::Division | DecimalFrom::Average))
                .or((matches!(e.ty(), ScalarTy::Decimal(_)))
                    .then_some(DecimalFrom::Product(Some(places)))),
            BinOp::Add | BinOp::Sub => find(lhs).or_else(|| find(rhs)),
        },
        BExpr::Neg { expr, .. } => find(expr),
        BExpr::Fn { name, args, .. } if name == "round" => match args.get(1) {
            Some(BExpr::Lit {
                value: Expr::IntLit { .. },
                ..
            }) if places > 0 => Some(DecimalFrom::Rounded(places)),
            _ => None,
        },
        BExpr::Fn { args, .. } => args.iter().find_map(find),
        BExpr::Cond { arms, else_, .. } => arms
            .iter()
            .find_map(|(_, v)| find(v))
            .or_else(|| find(else_)),
        BExpr::Agg { func, .. } if func == "avg" => Some(DecimalFrom::Average),
        BExpr::Agg { arg: Some(arg), .. } => find(arg),
        BExpr::Col { column, ty, .. } => named(column.clone(), *ty),
        BExpr::Param { name, ty, .. } => named(format!("${name}"), *ty),
        _ => None,
    }
}

fn named(name: String, ty: ScalarTy) -> Option<DecimalFrom> {
    match ty {
        ScalarTy::Decimal(p) => Some(DecimalFrom::Named(name, p)),
        _ => None,
    }
}

/// The unit [`crate`]'s widening multiplies by. No source text has its span.
fn is_unit(e: &BExpr) -> bool {
    matches!(e, BExpr::Lit { value: Expr::DecimalLit { span, .. }, .. }
        if *span == Span::new(0, 0, 0, 0))
}
