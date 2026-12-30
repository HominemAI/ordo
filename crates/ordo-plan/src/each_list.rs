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

use std::borrow::Cow;

use ordo_schema::routine::{params_of_read, params_of_write};
use ordo_schema::Schema;
use ordo_sema::{Registry, SemaError};
use ordo_syntax::decl::{OpBody, OpDecl, ParamDecl, WriteStmt};
use ordo_syntax::{element_param, Ident, Span};

fn invalid(span: Span, message: String) -> SemaError {
    SemaError {
        code: "invalid_each",
        message,
        span,
    }
}

/// `op` with each element's field declared as the parameter it is
/// (`lines.qty: int`), so a check that looks a parameter up by name finds
/// it. An op without a list is borrowed as it is.
pub fn with_element_params(op: &OpDecl) -> Cow<'_, OpDecl> {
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
    Cow::Owned(op)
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
