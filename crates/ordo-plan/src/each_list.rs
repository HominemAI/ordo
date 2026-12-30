//! **`$list each ->` in a write op** (DL §3, "`each` over a list
//! parameter"; `docs/plan-each-list-parameter.md`).
//!
//! An element's field is a parameter whose name has a dot in it,
//! `$lines.qty`, typed as the list declares it. That is what a routine's
//! `each ->` makes of its row's fields ([`crate::each`]), so the write rules
//! run over a block's statements exactly as over any write op, and the
//! write path binds the names once per element.
//!
//! This module is the part a plain write op has no rule for: where a list
//! may be declared, where its elements may be named, and which writes a
//! block may hold. All of it is `invalid_each`.
//!
//! It is also `allocate`'s one home (DL §3, Allocation). An element's part
//! is one more field of the element ([`lift_allocates`]), so a write reads
//! it as it reads `$shares.member`.

use std::borrow::Cow;

use ordo_schema::routine::{params_of_read, params_of_write, visit_write};
use ordo_schema::Schema;
use ordo_sema::{MoneyParam, Registry, SemaError};
use ordo_syntax::decl::{OpBody, OpDecl, ParamDecl, ScalarTy, WriteStmt};
use ordo_syntax::{declared_param, element_param, Expr, Ident, Span};

use crate::AllocateMode;

fn invalid(span: Span, message: String) -> SemaError {
    SemaError {
        code: "invalid_each",
        message,
        span,
    }
}

/// `op` with each element's field declared as the parameter it is
/// (`lines.qty: int`), and its part of each split as money, so a check that
/// looks a parameter up by name finds it. An op without a list is borrowed
/// as it is.
pub fn with_element_params<'a>(op: &'a OpDecl, splits: &[Split]) -> Cow<'a, OpDecl> {
    if op.params.iter().all(|p| p.list.is_none()) {
        return Cow::Borrowed(op);
    }
    let mut op = op.clone();
    let mut fields = Vec::new();
    for p in &op.params {
        for f in p.list.iter().flat_map(|l| &l.fields) {
            fields.push(ParamDecl {
                name: Ident {
                    name: element_param(&p.name.name, &f.name.name),
                    span: f.name.span,
                },
                ..f.clone()
            });
        }
    }
    op.params.extend(fields);
    op.params.extend(splits.iter().map(|s| ParamDecl {
        name: Ident {
            name: s.part.clone(),
            span: s.total.span(),
        },
        ty: ScalarTy::Money(s.places),
        max: None,
        text_max: None,
        default: None,
        filled: false,
        list: None,
        span: s.total.span(),
    }));
    Cow::Owned(op)
}

/// Every parameter of `op` that is money: its own, each element's field, and
/// its part of each split. The binder is told this at registration and at
/// each call, so both type a value alike.
pub fn money_params(op: &OpDecl, splits: &[Split]) -> Vec<(String, MoneyParam)> {
    let own = |name: String, ty: ScalarTy| match ty {
        ScalarTy::Money(p) => Some((name, MoneyParam::Declared(p))),
        _ => None,
    };
    let mut out = Vec::new();
    for p in &op.params {
        match &p.list {
            Some(l) => out.extend(
                l.fields
                    .iter()
                    .filter_map(|f| own(element_param(&p.name.name, &f.name.name), f.ty)),
            ),
            None => out.extend(own(p.name.name.clone(), p.ty)),
        }
    }
    out.extend(
        splits
            .iter()
            .map(|s| (s.part.clone(), MoneyParam::Part(s.places))),
    );
    out
}

/// One `allocate(<total>, $list.<weight>[, <mode>])` of an op. Two calls
/// written alike are one split.
#[derive(Debug, Clone)]
pub struct Split {
    pub list: String,
    /// The element's field that holds its weight.
    pub weight: String,
    /// A `money` parameter of the op, or an amount written out.
    pub total: Expr,
    /// The places of the money it splits, and of every part.
    pub places: u8,
    pub mode: AllocateMode,
    /// The parameter an element's part is bound as. It has a `(` in it, so
    /// no field an author declares has its name.
    pub part: String,
}

impl Split {
    /// Each element's part, in list order, as a money literal in major
    /// units. `total` is the value of [`Split::total`].
    pub fn parts(&self, total: &Expr, weights: &[i64]) -> Result<Vec<Expr>, String> {
        let (digits, span) = match total {
            Expr::DecimalLit { digits, span } => (digits.clone(), *span),
            Expr::IntLit { value, span } => (value.to_string(), *span),
            other => {
                return Err(format!(
                    "internal: the total of `{}` is no amount: {other:?}",
                    self.part
                ))
            }
        };
        let parts = crate::allocate_at_places(&digits, self.places, weights, self.mode)?;
        Ok(parts
            .into_iter()
            .map(|digits| Expr::DecimalLit { digits, span })
            .collect())
    }
}

/// Every `$list.<field>` an `allocate` of this op weighs by, as
/// `list.field`. A caller's value for one is 0 or more.
pub fn weight_params(op: &OpDecl) -> Vec<String> {
    let mut out = Vec::new();
    let OpBody::Write(stmts) = &op.body else {
        return out;
    };
    for stmt in stmts {
        visit_write(stmt, &mut |e| {
            if let Some([_, Expr::Param { name, .. }, ..]) = allocate_args(e) {
                if !out.contains(name) {
                    out.push(name.clone());
                }
            }
        });
    }
    out
}

fn allocate_args(e: &Expr) -> Option<&[Expr]> {
    match e {
        Expr::FnCall { name, args, .. } if name.name == "allocate" => Some(args),
        _ => None,
    }
}

/// **Every `allocate` of a write op, turned into the parameter its part is
/// bound as.** What checks and runs the statements afterwards sees an
/// ordinary element's field, of the total's money
/// ([`with_element_params`]). Answers the splits a call computes.
///
/// `allocate` outside its one form (inside `$list each ->`, in a value a
/// `set` writes, over the block's own list) is `invalid_allocate`.
/// Registration and the write path both call this, so they agree.
pub fn lift_allocates(schema: &Schema, op: &mut OpDecl) -> Result<Vec<Split>, SemaError> {
    let mut splits: Vec<Split> = Vec::new();
    let OpBody::Write(stmts) = &mut op.body else {
        return Ok(splits);
    };
    for stmt in stmts.iter_mut() {
        let mut found = false;
        visit_write(stmt, &mut |e| found |= allocate_args(e).is_some());
        if !found {
            continue;
        }
        if let WriteStmt::Set {
            entity,
            fields,
            each: Some(each),
            ..
        } = stmt
        {
            for (field, value) in fields {
                let slot = schema
                    .entity(&entity.name)
                    .and_then(|e| e.field(&field.name))
                    .map(|f| f.ty.value_ty());
                let site = Site {
                    op: &op.name.name,
                    params: &op.params,
                    list: &each.list.name,
                    entity: &entity.name,
                    field: &field.name,
                    slot,
                };
                site.lift(value, &mut splits)?;
                site.lands(value, &splits)?;
            }
        }
        // What is left is at no site a part can be bound for.
        let in_block = stmt.each().is_some();
        let mut left = None;
        visit_write(stmt, &mut |e| {
            if allocate_args(e).is_some() && left.is_none() {
                left = Some(e.span());
            }
        });
        if let Some(span) = left {
            let why = if in_block {
                "it is in a condition"
            } else {
                "there is no list here to split among"
            };
            return Err(invalid_allocate(&op.name.name, span, why));
        }
    }
    Ok(splits)
}

/// The one wording of [`lift_allocates`]' refusals.
fn invalid_allocate(op: &str, span: Span, why: &str) -> SemaError {
    SemaError {
        code: "invalid_allocate",
        message: format!(
            "`{op}` calls `allocate`, and {why}. Its one legal form is \
             `allocate($total, $list.weight)`, in a value a `set` writes inside \
             `$list each ->` (DL §3, Allocation)"
        ),
        span,
    }
}

/// One value a block's `set` writes.
struct Site<'a> {
    op: &'a str,
    params: &'a [ParamDecl],
    list: &'a str,
    entity: &'a str,
    field: &'a str,
    slot: Option<ScalarTy>,
}

impl Site<'_> {
    fn lift(&self, e: &mut Expr, splits: &mut Vec<Split>) -> Result<(), SemaError> {
        if let Some(args) = allocate_args(e) {
            let split = self.split(args, e.span())?;
            let name = split.part.clone();
            if splits.iter().all(|s| s.part != name) {
                splits.push(split);
            }
            *e = Expr::Param {
                name,
                span: e.span(),
            };
            return Ok(());
        }
        match e {
            Expr::Neg { expr, .. } => self.lift(expr, splits),
            Expr::Binary { lhs, rhs, .. } => {
                self.lift(lhs, splits)?;
                self.lift(rhs, splits)
            }
            Expr::FnCall { args, .. } => args.iter_mut().try_for_each(|a| self.lift(a, splits)),
            // An arm's value, and never its condition.
            Expr::Cond { arms, else_, .. } => {
                for a in arms {
                    self.lift(&mut a.value, splits)?;
                }
                self.lift(else_, splits)
            }
            _ => Ok(()),
        }
    }

    /// A part that is the whole value lands in its field as any money does:
    /// at the same places, or in a `decimal` that holds them.
    fn lands(&self, value: &Expr, splits: &[Split]) -> Result<(), SemaError> {
        let Expr::Param { name, span } = value else {
            return Ok(()); // The binder types an expression.
        };
        let Some(split) = splits.iter().find(|s| s.part == *name) else {
            return Ok(());
        };
        let (Some(slot), p) = (self.slot, split.places) else {
            return Ok(()); // An unknown field is another check's answer.
        };
        let (code, fix) = match slot {
            ScalarTy::Money(q) if q == p => return Ok(()),
            ScalarTy::Decimal(q) if q >= p => return Ok(()),
            ScalarTy::Money(q) => (
                "money_places_mismatch",
                format!("Take the total as `money({q})`"),
            ),
            _ => ("param_type_mismatch", "Write it to a `money` field".into()),
        };
        Err(SemaError {
            code,
            message: format!(
                "`{}` writes `{}.{}`, which is `{}`, from a part of a `money({p})` total. {fix}",
                self.op,
                self.entity,
                self.field,
                slot.spelled()
            ),
            span: *span,
        })
    }

    fn split(&self, args: &[Expr], span: Span) -> Result<Split, SemaError> {
        let refuse = |why: String| Err(invalid_allocate(self.op, span, &why));
        let is_null = |p: &ParamDecl| matches!(p.default, Some(Expr::NullLit { .. }));
        let [total, weight, mode @ ..] = args else {
            return refuse("it takes a total and a weight".into());
        };

        let written = ordo_sema::fold_neg_lit(total);
        let (places, spelled) = match &written {
            Expr::Param { name, .. } if !name.contains('.') => {
                match declared_param(self.params, name).map(|p| (p.ty, is_null(p))) {
                    Some((ScalarTy::Money(_), true)) => {
                        return refuse(format!(
                            "its total `${name}` may be `null`. Drop the default"
                        ))
                    }
                    Some((ScalarTy::Money(p), false)) => (p, format!("${name}")),
                    _ => {
                        return refuse(format!(
                            "its total `${name}` is not a `money` parameter of the op"
                        ))
                    }
                }
            }
            Expr::IntLit { .. } | Expr::DecimalLit { .. } => {
                let Some(ScalarTy::Money(p)) = self.slot else {
                    return refuse(format!(
                        "its total is an amount written out, which takes its places from the \
                         `money` field it lands in, and `{}.{}` is not `money`",
                        self.entity, self.field
                    ));
                };
                if let Err(why) = ordo_schema::stored_numeric(ScalarTy::Money(p), &written) {
                    return Err(SemaError {
                        code: "implicit_rounding",
                        message: format!("`{}`: the total of `allocate`: {why}", self.op),
                        span,
                    });
                }
                let digits = match &written {
                    Expr::DecimalLit { digits, .. } => digits.clone(),
                    Expr::IntLit { value, .. } => value.to_string(),
                    _ => unreachable!("matched above"),
                };
                (p, format!("{digits} as money({p})"))
            }
            _ => {
                return refuse(
                    "its total is neither a `money` parameter of the op nor an amount written \
                     out"
                    .into(),
                )
            }
        };

        let field = match weight {
            Expr::Param { name, .. } => name
                .split_once('.')
                .filter(|(list, _)| *list == self.list)
                .and_then(|(_, f)| Some((f, declared_param(self.params, name)?))),
            _ => None,
        };
        let Some((field, decl)) = field.filter(|(_, d)| d.ty == ScalarTy::Int) else {
            return refuse(format!(
                "its weight is not an `int` field of an element of `${}`",
                self.list
            ));
        };
        if is_null(decl) {
            return refuse(format!(
                "its weight `${}.{field}` may be `null`. Give it a default of 0 or more, or \
                 none",
                self.list
            ));
        }
        if let Some(Expr::IntLit { value, .. }) = decl.default.as_ref().map(ordo_sema::fold_neg_lit)
        {
            if value < 0 {
                return refuse(format!(
                    "the default of its weight `${}.{field}` is below 0, and a weight is 0 or \
                     more",
                    self.list
                ));
            }
        }

        let mode = match mode {
            [] => AllocateMode::default(),
            [Expr::Path { segments, .. }] if segments.len() == 1 => {
                match AllocateMode::from_name(&segments[0].name) {
                    Some(m) => m,
                    None => return refuse(format!("`{}` is not a mode", segments[0].name)),
                }
            }
            _ => return refuse("its third argument is not a mode".into()),
        };
        Ok(Split {
            list: self.list.to_string(),
            weight: field.to_string(),
            part: element_param(
                self.list,
                &format!("allocate({spelled}, {field}, {})", mode.name()),
            ),
            total: written,
            places,
            mode,
        })
    }
}

/// Every registered op's lists and blocks, or the first that breaks a rule.
pub fn check_lists(schema: &Schema, registry: &Registry) -> Result<(), SemaError> {
    let mut names: Vec<&String> = registry.names().collect();
    names.sort();
    for name in names {
        if let Some(op) = registry.get(name) {
            check_op(schema, op)?;
        }
    }
    Ok(())
}

fn check_op(schema: &Schema, op: &OpDecl) -> Result<(), SemaError> {
    let name = &op.name.name;
    let stmts: &[WriteStmt] = match &op.body {
        OpBody::Write(stmts) => stmts,
        OpBody::Read(pl) => {
            if let Some(p) = op.params.iter().find(|p| p.list.is_some()) {
                return Err(invalid(
                    p.span,
                    format!(
                        "`{name}` is a read op and `${}` is a list. A list parameter is a \
                         write op's: it is written with `${} each -> set …`",
                        p.name.name, p.name.name
                    ),
                ));
            }
            return check_names(op, params_of_read(pl), None);
        }
    };
    for p in op.params.iter().filter(|p| p.list.is_some()) {
        let list = &p.name.name;
        if op.flags.public {
            return Err(invalid(
                p.span,
                format!(
                    "`{name}` is public and `${list}` is a list. A visitor's call may not say \
                     how many rows it writes. Take one row at a time, or remove `public`"
                ),
            ));
        }
        let used = |s: &WriteStmt| s.each().is_some_and(|e| e.list.name == *list);
        if !stmts.iter().any(used) {
            return Err(invalid(
                p.span,
                format!(
                    "`{name}` takes the list `${list}` and no block runs over it. Write \
                     `${list} each -> set …`, or drop the parameter"
                ),
            ));
        }
    }
    for stmt in stmts {
        if let Some(each) = stmt.each() {
            let list = &each.list.name;
            if !op
                .params
                .iter()
                .any(|p| p.name.name == *list && p.list.is_some())
            {
                return Err(not_a_list(op, list, each.list.span));
            }
            check_one_row(schema, name, list, stmt)?;
        }
        check_names(op, params_of_write(stmt), stmt.each().map(|e| &e.list))?;
    }
    Ok(())
}

/// A statement of a block touches at most 1 row per element, so the
/// element limit is what bounds the op.
fn check_one_row(schema: &Schema, op: &str, list: &str, stmt: &WriteStmt) -> Result<(), SemaError> {
    let label = crate::writes::stmt_label(schema, stmt);
    let (verb, entity, span, fix) = match stmt {
        WriteStmt::Set { entity, span, .. } if label == "bulk" => (
            "set",
            entity,
            *span,
            format!("`set {} {{ id: ${list}.<field>, … }}`", entity.name),
        ),
        WriteStmt::Del { entity, span, .. } if label != "deletes" => (
            "del",
            entity,
            *span,
            format!("`del {} {{ id: ${list}.<field> }}`", entity.name),
        ),
        _ => return Ok(()),
    };
    let does = if label.contains("subtree") {
        "deletes a whole subtree"
    } else {
        "may match many rows"
    };
    Err(invalid(
        span,
        format!(
            "`{op}`: `{verb} {}` {does}, and it is inside `${list} each ->`, where a statement \
             writes at most 1 row for each element. Address the row: {fix}",
            entity.name
        ),
    ))
}

/// Every `$name` and `$list.field` in one statement (or one read), held to
/// where it may be written. `block` is the list the statement runs over.
fn check_names(
    op: &OpDecl,
    named: Vec<(String, Span)>,
    block: Option<&Ident>,
) -> Result<(), SemaError> {
    let opname = &op.name.name;
    let list_of = |n: &str| {
        op.params
            .iter()
            .find(|p| p.name.name == n)
            .and_then(|p| p.list.as_ref())
    };
    for (name, span) in named {
        let Some((list, field)) = name.split_once('.') else {
            if list_of(&name).is_some() {
                return Err(invalid(
                    span,
                    format!(
                        "`{opname}`: `${name}` is a list; write `${name}.<field>` inside \
                         `${name} each ->`"
                    ),
                ));
            }
            continue;
        };
        let Some(ty) = list_of(list) else {
            return Err(not_a_list(op, list, span));
        };
        if !ty.fields.iter().any(|f| f.name.name == field) {
            let fields: Vec<String> = ty
                .fields
                .iter()
                .map(|f| format!("`{}`", f.name.name))
                .collect();
            return Err(invalid(
                span,
                format!(
                    "`{opname}`: an element of `${list}` has no field `{field}`; it has {}",
                    fields.join(", ")
                ),
            ));
        }
        if block.is_none_or(|b| b.name != list) {
            return Err(invalid(
                span,
                format!(
                    "`{opname}`: `${name}` names one element; it is legal after \
                     `${list} each ->`"
                ),
            ));
        }
    }
    Ok(())
}

fn not_a_list(op: &OpDecl, name: &str, span: Span) -> SemaError {
    let declared = op.params.iter().any(|p| p.name.name == name);
    let fix = if declared || name == "caller" {
        format!("Only a parameter declared `${name}: list of {{ … }}` has elements")
    } else {
        format!("The op declares no `${name}`")
    };
    invalid(
        span,
        format!("`{}`: `${name}` is not a list. {fix}", op.name.name),
    )
}
