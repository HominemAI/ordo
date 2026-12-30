//! Running a routine's body through the write protocol (checklist 12a).
//!
//! A routine is not a caller (DL §8, "Routines are not callers"). It runs
//! the statements its body declares, as one command group attributed
//! `routine:<name>@<version>`, through [`Fixture::run_write_on`]: the same
//! locks, images, checks and chain append as any op. Two things differ, and
//! both are R-G20:
//!
//! - **Guards pass.** The run is planned against a view of the schema whose
//!   entities carry no guards, the way the door's rule-6 view clears acl
//!   guards: by their not being there, so nothing downstream decides.
//! - **A change routine is bounded to the rows its trigger reaches.** Unless
//!   its `run` header says `unguarded`, every statement's condition is
//!   narrowed to `id in (<reachable ids>)` before it is planned, and an
//!   entity with no reachable rows gets `false`. The runtime resolves the
//!   reachable set (`ordo_exec::triggers::reachable`) and hands it in.
//!
//! The op the body runs as lives in a registry made for the run, so a
//! routine is never callable through the door.
//!
//! # An op a triggered function calls
//!
//! [`Fixture::run_used_op_on`] runs one op from a triggered function's
//! `uses` (`plan-backend-functions.md` §7). It is a body a trigger woke, so
//! it goes through the same two halves a routine's does: a write through
//! `write_woken`, a read through `read_woken`. Only the actor differs.
//!
//! # `each ->`
//!
//! A routine whose body is `<pipeline> each -> <writes>` first reads: the
//! pipeline is bound under the run's provenance (`ordo_plan::each`), so a
//! change run reads only rows reachable from the changed ones, and at most
//! `each_max + 1` rows are fetched. Then, under one batch, the writes run
//! once per row with that row's values written in where the emission names
//! them. One batch is one command group: a run is one group, whatever the
//! number of rows, and its revert undoes the whole run.
//!
//! A run handles at most `each_max` rows. The summary says when more
//! matched. Nothing is carried to the next run: a body whose writes take
//! a row out of its selection finishes the rest over the next runs, and
//! one whose writes leave rows matching meets the same first rows again.

use ordo_commandlog::Actor;
use ordo_syntax::ast::{Condition, Expr, Ident};
use ordo_syntax::decl::{OpBody, OpDecl, OpFlags, RoutineDecl, ScalarTy, SourceArg, WriteStmt};
use serde_json::{json, Value};

use crate::refuse;
use crate::write::{WriteDb, WriteFail, WriteLog};
use crate::Fixture;

/// The rows a change-woken run may touch, per entity. `None` is "guards
/// pass": a clock run, or a change routine whose header says `unguarded`.
pub type RoutineRows = Option<std::collections::BTreeMap<String, Vec<String>>>;

/// What one op a triggered function called came to.
#[derive(Debug, Clone, PartialEq)]
pub enum UsedOp {
    /// A read's rows as the database wrote them, sealed fields opened, with
    /// each output's name and type.
    Read {
        cells: Vec<Vec<Option<String>>>,
        outputs: Vec<(String, ScalarTy)>,
    },
    /// A write's summary. It staged a group in the log, unless the bound
    /// left it nothing to change.
    Wrote(Value),
}

/// What a run's rows say about what its reads may see (R-G20).
fn provenance(rows: &RoutineRows) -> ordo_sema::Provenance {
    match rows {
        None => ordo_sema::Provenance::Clock,
        Some(map) => ordo_sema::Provenance::Listener(ordo_sema::TriggerRows(map.clone())),
    }
}

/// The date a run's `since` windows anchor to.
fn run_clock(now: u64) -> ordo_sema::Clock {
    let (y, m, d, _, _, _) = civil(now);
    ordo_sema::Clock::at(y as i32, m as u8, d as u8)
}

impl Fixture {
    /// Run `routine`'s body once, as `actor` (`<name>@<version>`), at
    /// `now` (unix seconds, UTC).
    ///
    /// Returns the write summary. A run that changed nothing returns `Ok`
    /// and leaves `log` with no pending group, which the caller reads as
    /// "nothing to append".
    ///
    /// `each_max` is the most rows an `each` body handles in one run; a
    /// plain write body ignores it.
    #[allow(clippy::too_many_arguments)]
    pub fn run_routine_on(
        &self,
        db: &dyn WriteDb,
        log: &mut WriteLog,
        routine: &RoutineDecl,
        actor: &str,
        rows: &RoutineRows,
        now: u64,
        each_max: usize,
    ) -> Result<Value, WriteFail> {
        if routine.each.is_some() {
            return self.run_each_on(db, log, routine, actor, rows, now, each_max);
        }
        let actor = Actor::Routine(actor.to_string());
        log.act_as_woken(actor.clone());
        log.run_at(now);
        self.guards_passed()
            .write_woken(
                db,
                log,
                ordo_schema::routine::routine_op(routine),
                &routine_call(routine, now),
                &actor,
                rows,
            )
            .map(|w| w.unwrap_or_else(|| Value::Array(Vec::new())))
    }

    /// Run op `name` once for a function a trigger woke, as `actor`
    /// ([`Actor::Function`]), at `now`. `call` is the call as source, with
    /// its arguments as literals.
    ///
    /// Routine rules hold: guards pass, and with `rows` the op reads and
    /// writes only the rows the changed ones reach. The op's own
    /// `unguarded` lifts nothing. A read answers its first `max_rows` rows.
    #[allow(clippy::too_many_arguments)]
    pub fn run_used_op_on(
        &self,
        db: &dyn WriteDb,
        log: &mut WriteLog,
        name: &str,
        call: &str,
        actor: &Actor,
        rows: &RoutineRows,
        now: u64,
        max_rows: usize,
    ) -> Result<UsedOp, WriteFail> {
        let mut op = self
            .registry
            .get(name)
            .ok_or_else(|| format!("unknown_source: no op `{name}`"))?
            .clone();
        let pl = ordo_syntax::parse_pipeline(call)
            .map_err(|e| format!("parse: {} at {}", e.message, e.span))?;
        let args = pl
            .sources
            .first()
            .map(|s| s.args.as_slice())
            .unwrap_or_default();
        if let OpBody::Write(stmts) = &mut op.body {
            for s in stmts {
                name_addressed_row(s, args, &op.params);
            }
            op.flags.unguarded = false;
            log.act_as_woken(actor.clone());
            log.run_at(now);
            return self
                .guards_passed()
                .write_woken(db, log, op, call, actor, rows)
                .map(|w| UsedOp::Wrote(w.unwrap_or_else(|| Value::Array(Vec::new()))));
        }
        let mut q = ordo_sema::bind_woken_op(
            &self.schema,
            &self.registry,
            &op,
            Some(args),
            provenance(rows),
            run_clock(now),
        )
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
        // The row's id rides each row, as on the read path of the door.
        let _ = ordo_plan::artifact::project_row_key(&mut q);
        let read = self.read_woken(db, &mut q, &[], max_rows as i64, &format!("op `{name}`"))?;
        Ok(UsedOp::Read {
            cells: read.cells,
            outputs: read.outputs,
        })
    }

    /// This fixture with no entity guarded: "guards pass" (R-G20), by their
    /// not being there, so nothing downstream decides.
    fn guards_passed(&self) -> Fixture {
        let mut schema = self.schema.clone();
        for e in &mut schema.entities {
            e.guards = None;
        }
        self.with_schema(schema)
    }
}

/// What a woken read answered.
struct WokenRead {
    cells: Vec<Vec<Option<String>>>,
    outputs: Vec<(String, ScalarTy)>,
    /// The tenants at a peer that refused the call (`peer <name> at`).
    refused: Vec<ordo_plan::each::RefusedTenant>,
}

/// **The two halves of a body a trigger woke**, a routine's or an op's that
/// a triggered function calls. Every such write and read goes through here.
impl Fixture {
    /// Run `op`'s writes as `actor`, each narrowed to `rows` first. Called
    /// on [`Fixture::guards_passed`]'s view, whose registry is this run's
    /// own. `None` when the bound left no statement.
    fn write_woken(
        &mut self,
        db: &dyn WriteDb,
        log: &mut WriteLog,
        mut op: OpDecl,
        call: &str,
        actor: &Actor,
        rows: &RoutineRows,
    ) -> Result<Option<Value>, WriteFail> {
        if let (Some(reach), OpBody::Write(stmts)) = (rows, &mut op.body) {
            *stmts = stmts
                .iter()
                .map(|s| bound_stmt(s, reach))
                .filter_map(Result::transpose)
                .collect::<Result<_, _>>()?;
            if stmts.is_empty() {
                return Ok(None);
            }
        }
        self.registry.replace_from(&ordo_syntax::Program {
            ops: vec![op],
            ..ordo_syntax::Program::default()
        });
        self.run_write_on(db, log, call, Some(&actor.to_string()))
            .map(Some)
    }

    /// Run the bound read `q`, at most `fetch` rows of it. `at` names the
    /// row fields that hold the tenant to read at a peer. `what` names the
    /// body in a refusal.
    fn read_woken(
        &self,
        db: &dyn WriteDb,
        q: &mut ordo_sema::Query,
        at: &[ordo_plan::each::RowSpace],
        fetch: i64,
        what: &str,
    ) -> Result<WokenRead, WriteFail> {
        self.resolve_blind(q, &[])?;
        // A read of a peer through its door is asked of the granter here,
        // as a guard's read inside a write is (`WriteDb::serve_peers`).
        // Before the run's own limit is set: that limit is this
        // deployment's, and is not sent to the granter as a `take`.
        // A tenant a row named that refused the call is answered here, not
        // failed: its rows are skipped by the caller (owner, 2026-12-24).
        let refused = db.serve_peers_at(q, &self.plan_space(), at)?;
        let keep = q.limit.as_ref().and_then(|l| l.at_most());
        if keep.is_none_or(|n| n > fetch) {
            q.limit = Some(ordo_sema::ir::Limit::Lit(fetch));
        }
        let plan = ordo_plan::plan(q, &self.plan_space()).map_err(|e| format!("plan: {e}"))?;
        if !plan.params.is_empty() {
            return Err(refuse!(
                "{what}: unbound parameters remain: {:?}",
                plan.params
            ));
        }
        let mut cells = db.rows(&plan.sql)?;
        self.open_host_values(&mut cells, &plan)?;
        Ok(WokenRead {
            cells,
            outputs: plan.outputs,
            refused,
        })
    }
}

impl Fixture {
    /// Run an `each` routine once: read, then write per row, as one group.
    #[allow(clippy::too_many_arguments)]
    fn run_each_on(
        &self,
        db: &dyn WriteDb,
        log: &mut WriteLog,
        routine: &RoutineDecl,
        actor: &str,
        rows: &RoutineRows,
        now: u64,
        each_max: usize,
    ) -> Result<Value, WriteFail> {
        let pl = routine.each.as_ref().expect("an each routine");
        let params = routine_params(routine, now);
        let (mut q, outputs) = ordo_plan::each::bind_each(
            &self.schema,
            &self.registry,
            routine,
            &params,
            provenance(rows),
            run_clock(now),
        )
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
        // `each -> peer <name> at <field>`: the row's field is the tenant
        // its reads of that peer are made in (owner, 2026-12-22, ask 9).
        let at = ordo_plan::each::row_spaces(routine, &outputs)
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        // One more than the limit, so the run can tell "exactly the limit"
        // from "more matched".
        let fetch = each_max.saturating_add(1) as i64;
        let WokenRead {
            mut cells, refused, ..
        } = self.read_woken(
            db,
            &mut q,
            &at,
            fetch,
            &format!("routine `{}`", routine.name.name),
        )?;
        let more = cells.len() > each_max;
        cells.truncate(each_max);
        // A row that names no tenant at a peer it reads per row is skipped:
        // it never falls back to the peer's default space.
        let named: Vec<usize> = at
            .iter()
            .map(|a| {
                outputs
                    .iter()
                    .position(|(n, _)| *n == a.output)
                    .expect("row_spaces names outputs only")
            })
            .collect();
        let before = cells.len();
        cells.retain(|row| {
            named
                .iter()
                .all(|&i| row.get(i).is_some_and(|v| v.is_some()))
        });
        let skipped = before - cells.len();
        // A row naming a tenant that refused the call is skipped the same
        // way, and counted by peer: its rows, its tenants, and the granter's
        // fix (the first tenant's; each names its own the same way).
        let mut refusals: Vec<(String, u64, std::collections::BTreeSet<String>, String)> =
            Vec::new();
        if !refused.is_empty() {
            let at_output: Vec<(usize, &ordo_plan::each::RefusedTenant)> = refused
                .iter()
                .map(|r| {
                    let i = outputs
                        .iter()
                        .position(|(n, _)| *n == r.output)
                        .expect("a refused tenant names an output of the row");
                    (i, r)
                })
                .collect();
            cells.retain(|row| {
                let Some(r) = at_output
                    .iter()
                    .find(|(i, r)| row.get(*i).and_then(|v| v.as_deref()) == Some(&r.tenant))
                    .map(|(_, r)| r)
                else {
                    return true;
                };
                match refusals.iter_mut().find(|(p, ..)| *p == r.peer) {
                    Some((_, n, tenants, _)) => {
                        *n += 1;
                        tenants.insert(r.tenant.clone());
                    }
                    None => refusals.push((
                        r.peer.clone(),
                        1,
                        std::collections::BTreeSet::from([r.tenant.clone()]),
                        r.why.clone(),
                    )),
                }
                false
            });
        }

        let names: Vec<String> = outputs.iter().map(|(n, _)| n.clone()).collect();
        let scope = ordo_schema::routine::row_scope(pl, &names);

        let mut view = self.guards_passed();
        let call = routine_call(routine, now);
        let actor = Actor::Routine(actor.to_string());
        log.act_as_woken(actor.clone());
        log.run_at(now);
        // One group for the run. Opened here and closed on every path out,
        // as a leave does (`run_release_on`), so a refusal does not leave
        // the attempt's log batching.
        let opened = !log.in_batch();
        if opened {
            let correlation = format!("cg_{}", log.mint());
            log.open_batch(correlation);
        }
        let mut writes = Vec::new();
        let mut out = Ok(());
        for row in &cells {
            let r = self.each_row(
                db, log, &mut view, routine, &call, &actor, rows, &scope, &outputs, row,
            );
            match r {
                Ok(Some(v)) => writes.push(v),
                Ok(None) => {}
                Err(e) => {
                    out = Err(e);
                    break;
                }
            }
        }
        if opened {
            log.close_batch();
        }
        out?;
        let mut out = json!({
            "routine": routine.name.name,
            "rows": cells.len(),
            "more": more,
            "writes": writes,
        });
        if !at.is_empty() {
            out["skipped"] = json!(skipped);
            out["refused"] = Value::Array(
                refusals
                    .into_iter()
                    .map(|(peer, rows, tenants, why)| {
                        json!({ "peer": peer, "rows": rows, "tenants": tenants.len(), "why": why })
                    })
                    .collect(),
            );
        }
        Ok(out)
    }

    /// One row's writes. `None` when the bound left none of them.
    #[allow(clippy::too_many_arguments)]
    fn each_row(
        &self,
        db: &dyn WriteDb,
        log: &mut WriteLog,
        view: &mut Fixture,
        routine: &RoutineDecl,
        call: &str,
        actor: &Actor,
        rows: &RoutineRows,
        scope: &std::collections::BTreeMap<String, String>,
        outputs: &[(String, ScalarTy)],
        row: &[Option<String>],
    ) -> Result<Option<Value>, WriteFail> {
        let names: Vec<String> = outputs.iter().map(|(n, _)| n.clone()).collect();
        let name = routine.name.name.clone();
        let stmts = ordo_schema::routine::rewrite_emission(routine, &mut |rn| {
            let field = scope
                .get(&rn.spelled)
                .ok_or_else(|| ordo_schema::routine::not_in_row(&name, &rn.spelled, &names))?;
            let i = outputs
                .iter()
                .position(|(n, _)| n == field)
                .expect("the scope names outputs only");
            row_value(row.get(i).cloned().flatten(), outputs[i].1, rn.span)
        })
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let op = OpDecl {
            name: routine.name.clone(),
            params: routine.params.clone(),
            flags: OpFlags {
                unbounded: routine.flags.unbounded,
                reproducible: routine.flags.reproducible,
                unguarded: false,
                nopause: false,
                public: false,
                download: false,
            },
            body: OpBody::Write(stmts),
            span: routine.span,
        };
        view.write_woken(db, log, op, call, actor, rows)
    }
}

/// `$now` and `$today` as the literals the run's instant gives them.
pub fn routine_params(r: &RoutineDecl, now: u64) -> Vec<(String, Expr)> {
    r.params
        .iter()
        .filter_map(|p| match p.name.name.as_str() {
            "now" => Some(("now".to_string(), now_literal(now, p.span))),
            "today" => Some(("today".to_string(), today_literal(now, p.span))),
            _ => None,
        })
        .collect()
}

/// An instant as a `datetime` literal.
pub(crate) fn now_literal(now: u64, span: ordo_syntax::Span) -> Expr {
    let (y, m, d, hh, mm, ss) = civil(now);
    Expr::DatetimeLit {
        y: y as i32,
        m: m as u8,
        d: d as u8,
        hh: hh as u8,
        mm: mm as u8,
        ss: ss as u8,
        span,
    }
}

/// An instant's UTC day as a `date` literal.
pub(crate) fn today_literal(now: u64, span: ordo_syntax::Span) -> Expr {
    let (y, m, d, ..) = civil(now);
    Expr::DateLit {
        y: y as i32,
        m: m as u8,
        d: d as u8,
        span,
    }
}

/// A row's value, as read from the database, as the literal a write takes.
///
/// Money arrives in minor units and is written back in major units, which
/// is what a money literal means (27ak), so it lands as the same number of
/// minor units. A datetime with no fraction becomes a datetime literal; one
/// with a fraction or an offset other than UTC is passed as the text the
/// database wrote, which it reads back exactly.
pub fn row_value(
    cell: Option<String>,
    ty: ScalarTy,
    span: ordo_syntax::Span,
) -> Result<Expr, String> {
    let Some(s) = cell else {
        return Ok(Expr::NullLit { span });
    };
    let neg = |e: Expr| Expr::Neg {
        expr: Box::new(e),
        span,
    };
    Ok(match ty {
        ScalarTy::Text | ScalarTy::Uri | ScalarTy::Id => Expr::StrLit { value: s, span },
        ScalarTy::Int => Expr::IntLit {
            value: s.parse().map_err(|_| format!("`{s}` is not an int"))?,
            span,
        },
        ScalarTy::Bool => Expr::BoolLit {
            value: s == "t" || s == "true",
            span,
        },
        ScalarTy::Money(places) => {
            let minor: i128 = s.parse().map_err(|_| format!("`{s}` is not money"))?;
            let abs = minor.unsigned_abs();
            let lit = if places == 0 {
                Expr::IntLit {
                    value: abs as i128,
                    span,
                }
            } else {
                let scale = 10u128.pow(u32::from(places));
                Expr::DecimalLit {
                    digits: format!(
                        "{}.{:0width$}",
                        abs / scale,
                        abs % scale,
                        width = usize::from(places)
                    ),
                    span,
                }
            };
            if minor < 0 {
                neg(lit)
            } else {
                lit
            }
        }
        ScalarTy::Decimal(_) => {
            let (minus, digits) = match s.strip_prefix('-') {
                Some(rest) => (true, rest.to_string()),
                None => (false, s.clone()),
            };
            let lit = if digits.contains('.') {
                Expr::DecimalLit { digits, span }
            } else {
                Expr::IntLit {
                    value: digits
                        .parse()
                        .map_err(|_| format!("`{s}` is not a decimal"))?,
                    span,
                }
            };
            if minus {
                neg(lit)
            } else {
                lit
            }
        }
        ScalarTy::Date => {
            let p: Vec<&str> = s.split('-').collect();
            match p.as_slice() {
                [y, m, d] => Expr::DateLit {
                    y: y.parse().map_err(|_| format!("`{s}` is not a date"))?,
                    m: m.parse().map_err(|_| format!("`{s}` is not a date"))?,
                    d: d.parse().map_err(|_| format!("`{s}` is not a date"))?,
                    span,
                },
                _ => return Err(format!("`{s}` is not a date")),
            }
        }
        ScalarTy::Datetime => match utc_datetime(&s) {
            Some((y, m, d, hh, mm, ss)) => Expr::DatetimeLit {
                y,
                m,
                d,
                hh,
                mm,
                ss,
                span,
            },
            None => Expr::StrLit { value: s, span },
        },
        ScalarTy::Duration(unit) => {
            let n: i128 = s.parse().map_err(|_| format!("`{s}` is not a duration"))?;
            let lit = Expr::DurationLit {
                n: n.unsigned_abs() as u64,
                unit,
                span,
            };
            if n < 0 {
                neg(lit)
            } else {
                lit
            }
        }
        ScalarTy::Blob | ScalarTy::Json => {
            return Err(format!(
                "a `{}` value cannot be carried into a write",
                ty.spelled()
            ))
        }
    })
}

/// `2026-10-08 09:00:00+00` (or with `T` / `Z`) as its parts, when it is
/// whole seconds in UTC.
fn utc_datetime(s: &str) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let s = s
        .strip_suffix("+00")
        .or_else(|| s.strip_suffix("+00:00"))
        .or_else(|| s.strip_suffix('Z'))?;
    let (date, time) = s.split_once([' ', 'T'])?;
    let d: Vec<&str> = date.split('-').collect();
    let t: Vec<&str> = time.split(':').collect();
    match (d.as_slice(), t.as_slice()) {
        ([y, m, d], [hh, mm, ss]) if !ss.contains('.') => Some((
            y.parse().ok()?,
            m.parse().ok()?,
            d.parse().ok()?,
            hh.parse().ok()?,
            mm.parse().ok()?,
            ss.parse().ok()?,
        )),
        _ => None,
    }
}

/// The call that runs a routine's op: its name, and the parameters the
/// platform fills from the run's instant.
pub fn routine_call(r: &RoutineDecl, now: u64) -> String {
    let (y, m, d, hh, mm, ss) = civil(now);
    let args: Vec<String> = r
        .params
        .iter()
        .filter_map(|p| match p.name.name.as_str() {
            "now" => Some(format!(
                "$now: \"{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z\""
            )),
            "today" => Some(format!("$today: {y:04}-{m:02}-{d:02}")),
            _ => None,
        })
        .collect();
    if args.is_empty() {
        return r.name.name.clone();
    }
    format!("{}({})", r.name.name, args.join(", "))
}

/// `set e { id: $x, … }` in an op a function calls: `$x` as the literal the
/// call gives it (its default when the call names none), so [`bound_stmt`]
/// can check the row against the changed ones, as it does a routine's.
fn name_addressed_row(
    stmt: &mut WriteStmt,
    args: &[SourceArg],
    params: &[ordo_syntax::decl::ParamDecl],
) {
    let WriteStmt::Set {
        cond: None, fields, ..
    } = stmt
    else {
        return;
    };
    for (_, v) in fields.iter_mut().filter(|(f, _)| f.name == "id") {
        let Expr::Param { name: p, .. } = &*v else {
            continue;
        };
        let given = args.iter().find_map(|a| match a {
            SourceArg::Named { name, value, .. } if name.name == *p => Some(value.clone()),
            _ => None,
        });
        let default = || {
            params
                .iter()
                .find(|d| d.name.name == *p)
                .and_then(|d| d.default.clone())
        };
        if let Some(value) = given.or_else(default) {
            *v = value;
        }
    }
}

/// Narrow one statement to the rows a change-woken run may touch. `None`
/// is a statement the bound leaves nothing to do: an addressed converge
/// (`set e { id: "…", … }`) of a row the changed rows do not reach, which
/// is invisible to the run as a guard would make it.
fn bound_stmt(
    stmt: &WriteStmt,
    rows: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<Option<WriteStmt>, String> {
    let (entity, span) = match stmt {
        WriteStmt::Set { entity, span, .. } | WriteStmt::Del { entity, span, .. } => {
            (entity, *span)
        }
    };
    let ids = rows.get(&entity.name).cloned().unwrap_or_default();
    let reach = if ids.is_empty() {
        Condition::BareBool(Expr::BoolLit { value: false, span })
    } else {
        Condition::In {
            expr: Expr::Path {
                segments: vec![Ident {
                    name: "id".into(),
                    span,
                }],
                span,
            },
            list: ids
                .into_iter()
                .map(|value| Expr::StrLit { value, span })
                .collect(),
            span,
        }
    };
    let and = |c: &Condition| Condition::And {
        items: vec![c.clone(), reach.clone()],
        span,
    };
    Ok(Some(match stmt {
        WriteStmt::Set {
            binding,
            entity,
            cond: Some(c),
            fields,
            each,
            span,
        } => WriteStmt::Set {
            each: each.clone(),
            binding: binding.clone(),
            entity: entity.clone(),
            cond: Some(and(c)),
            fields: fields.clone(),
            span: *span,
        },
        // An addressed converge: the row is named, so it is written when
        // the changed rows reach it and left alone when they do not.
        WriteStmt::Set {
            cond: None, fields, ..
        } if fields.iter().any(|(f, _)| f.name == "id") => {
            let id = fields.iter().find(|(f, _)| f.name == "id").map(|(_, v)| v);
            return match id {
                Some(Expr::StrLit { value, .. }) => {
                    let reached = rows
                        .get(&entity.name)
                        .is_some_and(|ids| ids.iter().any(|i| i == value));
                    Ok(reached.then(|| stmt.clone()))
                }
                Some(Expr::NullLit { .. }) => Ok(None),
                _ => Err(format!(
                    "routine_out_of_bound: `set {} {{ id: … }}` in a run woken by a \
                     change addresses a row by a value the run cannot check against the \
                     changed rows",
                    entity.name
                )),
            };
        }
        // `ordo check` refuses this (`routine_out_of_bound`); refused here
        // too, so a program compiled by an older checker cannot reach it.
        WriteStmt::Set { cond: None, .. } => {
            return Err(format!(
                "routine_out_of_bound: `set {} {{ … }}` with no condition, in a run \
                 woken by a change",
                entity.name
            ))
        }
        WriteStmt::Del {
            entity,
            cond,
            subtree,
            each,
            span,
        } => WriteStmt::Del {
            each: each.clone(),
            entity: entity.clone(),
            cond: and(cond),
            subtree: *subtree,
            span: *span,
        },
    }))
}

/// Unix seconds to a UTC civil date and time (Howard Hinnant's algorithm).
pub fn civil(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_time_is_utc() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        // 2026-10-08T09:00:00Z
        assert_eq!(civil(1_791_450_000), (2026, 10, 8, 9, 0, 0));
    }
}
