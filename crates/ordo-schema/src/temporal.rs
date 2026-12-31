//! Dates, datetimes and durations meeting in arithmetic (DL §2, Duration
//! semantics; "Date and duration arithmetic").
//!
//! **One place says what the arithmetic means**, for every path that does
//! it: the binder's types, a constant folded at check time ([`shift_date`],
//! [`shift_datetime`]), the SQL a read, a write, a routine and a `check`
//! render ([`TimeOp::sql`]), and the write gate ([`type_of`]). A folded
//! constant and a value Postgres works out follow one rule:
//!
//! - `mo` and `y` move months and keep the day of the month, clamped to the
//!   target month's last day.
//! - Every other unit is an exact length. A `d` is 24 hours, in UTC.
//! - On a `date` the move starts at midnight UTC, and the result is the day
//!   it lands in. A duration **written** in the source must be whole days
//!   there ([`check_written`]).
//!
//! A duration expression is a whole count of its unit everywhere below the
//! binder (a `duration(w)` column holding 2 is two weeks), and its type
//! carries the unit. So a renderer that prints the count must take the unit
//! from the type; adding the bare count to a date is the defect this module
//! replaced.

use ordo_syntax::decl::ScalarTy;
use ordo_syntax::token::DurationUnit;
use ordo_syntax::{BinOp, Condition, Expr, Span};

use crate::ddl::{convert_duration, unit_ms};

const DAY_MS: i128 = 86_400_000;

/// A refused combination: its class, and what to write instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

fn refuse(code: &'static str, message: String) -> Refusal {
    Refusal { code, message }
}

/// What an operator over a date, a datetime or a duration does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeOp {
    /// `date ± duration`, or `duration + date` (`duration_first`).
    Shift {
        at: ScalarTy,
        by: DurationUnit,
        duration_first: bool,
    },
    /// `date - date` in days, `datetime - datetime` in milliseconds.
    Between { at: ScalarTy },
    /// Arithmetic on the count of one unit: `2 * 1mo`, `cadence + 1d`.
    Count(DurationUnit),
}

/// The operator table. `None`: no date, datetime or duration rule applies,
/// and the numeric and text rules answer.
pub fn time_op(op: BinOp, l: ScalarTy, r: ScalarTy) -> Result<Option<TimeOp>, Refusal> {
    use ScalarTy::{Date, Datetime, Duration, Int, Text};
    let is_time = |t| matches!(t, Date | Datetime);
    Ok(Some(match (op, l, r) {
        // `+` beside a text joins (DL §3, Text).
        (BinOp::Add, Text, _) | (BinOp::Add, _, Text) => return Ok(None),
        (BinOp::Add | BinOp::Sub, Date | Datetime, Duration(by)) => TimeOp::Shift {
            at: l,
            by,
            duration_first: false,
        },
        (BinOp::Add, Duration(by), Date | Datetime) => TimeOp::Shift {
            at: r,
            by,
            duration_first: true,
        },
        (BinOp::Sub, Date, Date) | (BinOp::Sub, Datetime, Datetime) => TimeOp::Between { at: l },
        // A whole number beside a date counts days, as it always has.
        (BinOp::Add | BinOp::Sub, Date, Int) | (BinOp::Add, Int, Date) => return Ok(None),
        (BinOp::Add | BinOp::Sub, Duration(a), Duration(b)) if a == b => TimeOp::Count(a),
        (BinOp::Add | BinOp::Sub, Duration(a), Duration(b)) => {
            return Err(units_differ(a, b, op.as_str()))
        }
        (BinOp::Add | BinOp::Sub | BinOp::Mul, Duration(u), Int)
        | (BinOp::Add | BinOp::Sub | BinOp::Mul, Int, Duration(u)) => TimeOp::Count(u),
        (BinOp::Mul, Duration(_), Duration(_)) => {
            return Err(refuse(
                "argument_type_mismatch",
                "a duration times a duration has no meaning: multiply a duration by a whole \
                 number, such as `2 * 1w`"
                    .into(),
            ))
        }
        (BinOp::Add | BinOp::Sub | BinOp::Mul, ScalarTy::Money(_), Duration(_))
        | (BinOp::Add | BinOp::Sub | BinOp::Mul, Duration(_), ScalarTy::Money(_)) => {
            return Err(refuse(
                "argument_type_mismatch",
                format!(
                    "`{} {} {}` has no meaning: a duration is a count of time and not an \
                     amount",
                    l.spelled(),
                    op.as_str(),
                    r.spelled()
                ),
            ))
        }
        _ if is_time(l) || is_time(r) => {
            return Err(refuse(
                "argument_type_mismatch",
                format!(
                    "`{} {} {}` has no meaning. A date or a datetime takes a duration \
                     (`+ 7d`, `- 1mo`), and two of the same type subtract to a duration",
                    l.spelled(),
                    op.as_str(),
                    r.spelled()
                ),
            ))
        }
        _ => return Ok(None),
    }))
}

fn units_differ(a: DurationUnit, b: DurationUnit, op: &str) -> Refusal {
    let (a, b) = (a.as_str(), b.as_str());
    refuse(
        "duration_unit_mismatch",
        format!(
            "`duration({a}) {op} duration({b})`: the two sides count different units and one \
             does not convert to the other exactly. Use one unit on both sides; to move a date \
             by both, add them one at a time (`due + 1mo + 2d`)"
        ),
    )
}

/// May these two be compared? A duration compares with a duration of its
/// own unit, and never with a date.
pub fn check_compare(l: ScalarTy, r: ScalarTy) -> Result<(), Refusal> {
    use ScalarTy::{Date, Datetime, Duration};
    match (l, r) {
        (Duration(a), Duration(b)) if a != b => Err(units_differ(a, b, "compared with")),
        (Date | Datetime, Duration(_)) | (Duration(_), Date | Datetime) => Err(refuse(
            "argument_type_mismatch",
            format!(
                "a `{}` does not compare with a `{}`: say what the duration counts from, such \
                 as `due <= $today + 7d`",
                l.spelled(),
                r.spelled()
            ),
        )),
        _ => Ok(()),
    }
}

/// The one unit a group of durations can be counted in, each given as its
/// unit and, for a literal, its count. A field or a parameter keeps its own
/// unit, and a literal takes the unit of the others where it is exact there
/// (`7d` beside a `duration(ms)`). `None` when there is no such unit.
pub fn common_unit(vals: &[(DurationUnit, Option<i128>)]) -> Option<DurationUnit> {
    vals.iter().map(|(u, _)| *u).find(|to| {
        vals.iter().all(|(u, n)| match n {
            Some(n) => convert_duration(*n, *u, *to).is_some(),
            None => u == to,
        })
    })
}

/// A duration literal's count and unit, a sign in front allowed.
pub fn written(e: &Expr) -> Option<(i128, DurationUnit)> {
    match e {
        Expr::DurationLit { n, unit, .. } => Some((i128::from(*n), *unit)),
        Expr::Neg { expr, .. } => written(expr).map(|(n, u)| (-n, u)),
        _ => None,
    }
}

/// `n` of a unit as the literal that says it, a sign in front where `n` is
/// negative. `None` when it is too large for one.
pub fn duration_lit(n: i128, unit: DurationUnit, span: Span) -> Option<Expr> {
    let lit = Expr::DurationLit {
        n: n.unsigned_abs().try_into().ok()?,
        unit,
        span,
    };
    Some(if n < 0 {
        Expr::Neg {
            expr: Box::new(lit),
            span,
        }
    } else {
        lit
    })
}

/// A duration written beside a `date` must be whole days: a date has no
/// time of day, so `+ 12h` would add nothing or a day, and neither is what
/// it says. Anything else is a value, known only when it arrives.
pub fn check_written(at: ScalarTy, by: &Expr) -> Result<(), Refusal> {
    let Some((n, unit)) = written(by) else {
        return Ok(());
    };
    let whole = unit_ms(unit).is_none_or(|k| n.checked_mul(k).is_some_and(|ms| ms % DAY_MS == 0));
    if at != ScalarTy::Date || whole {
        return Ok(());
    }
    Err(refuse(
        "duration_unit_mismatch",
        format!(
            "`{}{}` is not a whole number of days, and a `date` has no time of day. Write whole \
             days (`1d`), or use a `datetime`",
            n.abs(),
            unit.as_str()
        ),
    ))
}

impl TimeOp {
    pub fn result(self) -> ScalarTy {
        match self {
            TimeOp::Shift { at, .. } => at,
            TimeOp::Between { at } => ScalarTy::Duration(match at {
                ScalarTy::Date => DurationUnit::D,
                _ => DurationUnit::Ms,
            }),
            TimeOp::Count(u) => ScalarTy::Duration(u),
        }
    }

    /// **The one renderer.** `l` and `r` are the operands' SQL: a date is a
    /// `date`, a datetime a `timestamptz`, a duration its count.
    ///
    /// The move happens on a `timestamp` read in UTC, never on the
    /// `timestamptz` itself: Postgres would otherwise add months and days in
    /// the session's time zone. Every function here is immutable, which a
    /// `CHECK` needs. Postgres's `interval` clamps a month as
    /// [`shift_date`] does, and the cast to `date` takes the day it lands
    /// in.
    pub fn sql(self, op: BinOp, l: &str, r: &str) -> String {
        let sign = op.as_str();
        match self {
            TimeOp::Shift {
                at,
                by,
                duration_first,
            } => {
                let (from, n) = if duration_first { (r, l) } else { (l, r) };
                let unit = match by {
                    DurationUnit::Ms => "1 millisecond",
                    DurationUnit::S => "1 second",
                    DurationUnit::M => "1 minute",
                    DurationUnit::H => "1 hour",
                    DurationUnit::D => "1 day",
                    DurationUnit::W => "7 days",
                    DurationUnit::Mo => "1 month",
                    DurationUnit::Y => "1 year",
                };
                if at == ScalarTy::Date {
                    format!("({from} {sign} {n} * interval '{unit}')::date")
                } else {
                    format!(
                        "(({from} AT TIME ZONE 'UTC' {sign} {n} * interval '{unit}') \
                         AT TIME ZONE 'UTC')"
                    )
                }
            }
            TimeOp::Between { at: ScalarTy::Date } => format!("({l} - {r})::bigint"),
            TimeOp::Between { .. } => {
                format!("floor(EXTRACT(EPOCH FROM ({l} - {r})) * 1000)::bigint")
            }
            TimeOp::Count(_) => format!("({l} {sign} {r})"),
        }
    }
}

// ── the same arithmetic on constants ─────────────────────────────────────

/// Days since 1970-01-01 (Howard Hinnant's algorithm), exact.
pub fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The day `z` days after 1970-01-01.
pub fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    ((yoe + era * 400 + i64::from(m <= 2)) as i32, m, d)
}

fn last_day_of_month(y: i32, m: u8) -> u8 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// The day and the millisecond in it `n` units (signed) from a moment, in
/// UTC. `None` where the result is outside the years 1 to 9999, which are
/// the ones a literal can write.
fn shift(
    (y, m, d): (i32, u8, u8),
    ms_of_day: i128,
    n: i128,
    unit: DurationUnit,
) -> Option<((i32, u8, u8), i128)> {
    let (day, ms) = match unit_ms(unit) {
        Some(k) => {
            let ms = i128::from(days_from_civil(y, m, d)) * DAY_MS + ms_of_day;
            let ms = ms.checked_add(n.checked_mul(k)?)?;
            let days = i64::try_from(ms.div_euclid(DAY_MS)).ok()?;
            // 10,000 years either way, so the calendar cannot overflow.
            if days.abs() > 3_652_500 {
                return None;
            }
            (civil_from_days(days), ms.rem_euclid(DAY_MS))
        }
        None => {
            let months = convert_duration(n, unit, DurationUnit::Mo)?;
            let total = (i128::from(y) * 12 + i128::from(m) - 1).checked_add(months)?;
            let ny = i32::try_from(total.div_euclid(12)).ok()?;
            let nm = (total.rem_euclid(12) + 1) as u8;
            ((ny, nm, d.min(last_day_of_month(ny, nm))), ms_of_day)
        }
    };
    (1..=9999).contains(&day.0).then_some((day, ms))
}

/// `date + n units` (`n` negative for `-`), as [`TimeOp::sql`] answers it.
pub fn shift_date(from: (i32, u8, u8), n: i128, unit: DurationUnit) -> Option<(i32, u8, u8)> {
    shift(from, 0, n, unit).map(|(day, _)| day)
}

/// `datetime + n units`, on the day and the microsecond in it. A unit is a
/// whole number of milliseconds, so what is finer is carried across.
pub fn shift_datetime(
    day: (i32, u8, u8),
    us_of_day: u64,
    n: i128,
    unit: DurationUnit,
) -> Option<((i32, u8, u8), u64)> {
    let (day, ms) = shift(day, i128::from(us_of_day / 1000), n, unit)?;
    Some((day, u64::try_from(ms).ok()? * 1000 + us_of_day % 1000))
}

// ── over source, where nothing has been bound yet ────────────────────────

/// The type of an expression as far as time arithmetic needs it, and the
/// refusal of any that has no meaning. `leaf` types a path or a parameter.
/// `None`: not known here, so nothing is claimed about it.
pub fn type_of(
    e: &Expr,
    leaf: &dyn Fn(&Expr) -> Option<ScalarTy>,
) -> Result<Option<ScalarTy>, (Refusal, Span)> {
    Ok(match e {
        Expr::Path { .. } | Expr::Param { .. } => leaf(e),
        Expr::IntLit { .. } => Some(ScalarTy::Int),
        Expr::StrLit { .. } => Some(ScalarTy::Text),
        Expr::BoolLit { .. } => Some(ScalarTy::Bool),
        Expr::DateLit { .. } => Some(ScalarTy::Date),
        Expr::DatetimeLit { .. } => Some(ScalarTy::Datetime),
        Expr::DurationLit { unit, .. } => Some(ScalarTy::Duration(*unit)),
        Expr::DecimalLit { .. } | Expr::NullLit { .. } => None,
        Expr::Neg { expr, .. } => type_of(expr, leaf)?,
        Expr::Binary { op, lhs, rhs, span } => {
            let (Some(l), Some(r)) = (type_of(lhs, leaf)?, type_of(rhs, leaf)?) else {
                return Ok(None);
            };
            let (l, r) = one_unit((lhs, l), (rhs, r));
            let t = time_op(*op, l, r).map_err(|why| (why, *span))?;
            if let Some(TimeOp::Shift {
                at, duration_first, ..
            }) = t
            {
                let by = if duration_first { lhs } else { rhs };
                check_written(at, by).map_err(|why| (why, by.span()))?;
            }
            match t {
                Some(t) => Some(t.result()),
                None if l == ScalarTy::Text || r == ScalarTy::Text => Some(ScalarTy::Text),
                None if l == ScalarTy::Date || r == ScalarTy::Date => Some(ScalarTy::Date),
                None => (l == r && !matches!(op, BinOp::Div)).then_some(l),
            }
        }
        Expr::FnCall { name, args, .. } => {
            let mut tys = Vec::new();
            for a in args {
                tys.push(type_of(a, leaf)?);
            }
            match name.name.as_str() {
                "coalesce" | "least" | "greatest" => tys.into_iter().flatten().next(),
                "day" | "date" => Some(ScalarTy::Date),
                "datetime" => Some(ScalarTy::Datetime),
                _ => None,
            }
        }
        Expr::Cond { arms, else_, .. } => {
            let mut ty = None;
            for a in arms {
                check_cond(&a.condition, leaf)?;
                ty = ty.or(type_of(&a.value, leaf)?);
            }
            ty.or(type_of(else_, leaf)?)
        }
    })
}

/// Two durations' types once a literal among them has taken the other's
/// unit; every other pair as it is.
fn one_unit(l: (&Expr, ScalarTy), r: (&Expr, ScalarTy)) -> (ScalarTy, ScalarTy) {
    if let (ScalarTy::Duration(a), ScalarTy::Duration(b)) = (l.1, r.1) {
        let count = |e| written(e).map(|(n, _)| n);
        if let Some(u) = common_unit(&[(a, count(l.0)), (b, count(r.0))]) {
            return (ScalarTy::Duration(u), ScalarTy::Duration(u));
        }
    }
    (l.1, r.1)
}

/// [`type_of`] over every expression of a condition, and its comparisons.
pub fn check_cond(
    c: &Condition,
    leaf: &dyn Fn(&Expr) -> Option<ScalarTy>,
) -> Result<(), (Refusal, Span)> {
    let compare = |l: &Expr, r: &Expr, span: Span| {
        if let (Some(a), Some(b)) = (type_of(l, leaf)?, type_of(r, leaf)?) {
            let (a, b) = one_unit((l, a), (r, b));
            check_compare(a, b).map_err(|why| (why, span))?;
        }
        Ok(())
    };
    match c {
        Condition::Compare { lhs, rhs, span, .. } => compare(lhs, rhs, *span),
        Condition::In { expr, list, span } => {
            list.iter().try_for_each(|item| compare(expr, item, *span))
        }
        Condition::Text { lhs, rhs, .. } => {
            type_of(lhs, leaf)?;
            type_of(rhs, leaf).map(|_| ())
        }
        Condition::IsNull { expr, .. }
        | Condition::BareBool(expr)
        | Condition::Since { expr, .. }
        | Condition::Under { expr, .. }
        | Condition::Above { expr, .. } => type_of(expr, leaf).map(|_| ()),
        Condition::And { items, .. } | Condition::Or { items, .. } => {
            items.iter().try_for_each(|i| check_cond(i, leaf))
        }
        Condition::Not { inner, .. } => check_cond(inner, leaf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DurationUnit::*;

    /// Month ends, leap days, negatives and every unit. The same table is
    /// asked of Postgres in `ordo-conformance/tests/date_durations.rs`.
    #[test]
    fn a_date_moves_by_each_unit() {
        for (from, n, unit, to) in [
            ((2026, 1, 31), 1, Mo, (2026, 2, 28)),
            ((2024, 1, 31), 1, Mo, (2024, 2, 29)),
            ((2026, 3, 31), -1, Mo, (2026, 2, 28)),
            ((2026, 1, 15), -1, Mo, (2025, 12, 15)),
            ((2024, 2, 29), 1, Y, (2025, 2, 28)),
            ((2024, 2, 29), -4, Y, (2020, 2, 29)),
            ((2026, 1, 31), 1, W, (2026, 2, 7)),
            ((2026, 1, 3), -1, W, (2025, 12, 27)),
            ((2026, 1, 31), 1, D, (2026, 2, 1)),
            ((2026, 1, 31), 24, H, (2026, 2, 1)),
            // A stored value that is not whole days: the day it lands in.
            ((2026, 1, 31), 36, H, (2026, 2, 1)),
            ((2026, 1, 31), -36, H, (2026, 1, 29)),
            ((2026, 1, 31), -604_800_000, Ms, (2026, 1, 24)),
        ] {
            assert_eq!(shift_date(from, n, unit), Some(to), "{from:?} {n}{unit:?}");
        }
        assert_eq!(shift_date((9999, 12, 31), 1, D), None);
        assert_eq!(shift_date((2026, 1, 1), i128::MAX, W), None);
        assert_eq!(shift_date((2026, 1, 1), i128::MAX, Y), None);
    }

    #[test]
    fn a_datetime_moves_by_each_unit() {
        let at = |h: u64, m: u64| (h * 3600 + m * 60) * 1_000_000;
        for (n, unit, to) in [
            (1, Mo, ((2026, 2, 28), at(23, 30))),
            (1, Y, ((2027, 1, 31), at(23, 30))),
            (1, W, ((2026, 2, 7), at(23, 30))),
            (-1, D, ((2026, 1, 30), at(23, 30))),
            (2, H, ((2026, 2, 1), at(1, 30))),
            (45, M, ((2026, 2, 1), at(0, 15))),
            (-90, S, ((2026, 1, 31), at(23, 28) + 30_000_000)),
            (2000, Ms, ((2026, 1, 31), at(23, 30) + 2_000_000)),
        ] {
            let got = shift_datetime((2026, 1, 31), at(23, 30), n, unit);
            assert_eq!(got, Some(to), "{n}{unit:?}");
        }
        // A part of a second is kept, to the microsecond.
        assert_eq!(
            shift_datetime((2026, 1, 31), 250_001, -1, S),
            Some(((2026, 1, 30), at(23, 59) + 59_250_001))
        );
        assert_eq!(
            shift_datetime((2026, 1, 31), 0, 1, Ms),
            Some(((2026, 1, 31), 1000))
        );
    }

    #[test]
    fn a_literal_takes_the_unit_beside_it_or_none_does() {
        assert_eq!(common_unit(&[(Ms, None), (D, Some(7))]), Some(Ms));
        assert_eq!(common_unit(&[(W, Some(1)), (D, Some(1))]), Some(D));
        assert_eq!(common_unit(&[(Mo, None), (Y, Some(1))]), Some(Mo));
        assert_eq!(common_unit(&[(D, None), (H, None)]), None);
        assert_eq!(common_unit(&[(D, None), (H, Some(5))]), None);
        assert_eq!(common_unit(&[(D, Some(30)), (Mo, Some(1))]), None);
    }
}
