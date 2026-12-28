//! Date values: what a value a user types (fixed like `2026-11-15` or
//! relative like `1m`, `30d/d`, `24h/now`) stands for, and how a date
//! filter becomes SQL. See `docs/time-resolution.md`.
//!
//! Every value is a half-open period `[start, end)`: a relative value is
//! the whole period of its grain, a fixed date is its day, and a fixed
//! timestamp or a `/now` value is an instant (`start == end`). A filter
//! takes the bound its predicate needs and is written as `>=` and `<`,
//! never as an inclusive `BETWEEN`, so a timestamp column keeps every row
//! of the last day.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use regex::Regex;
use std::cell::Cell;
use std::sync::LazyLock;
use zsql_dialect::Dialect;
use zsql_semantic::{DataType, Field, Predicate};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grain {
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Grain {
    fn from_letter(s: &str) -> Option<Grain> {
        Some(match s {
            "h" => Grain::Hour,
            "d" => Grain::Day,
            "w" => Grain::Week,
            "m" => Grain::Month,
            "q" => Grain::Quarter,
            "y" => Grain::Year,
            _ => return None,
        })
    }

    /// A field's `grains` entry (`day`, `week`, `month`, ...).
    pub fn from_name(s: &str) -> Option<Grain> {
        Some(match s.trim().to_lowercase().as_str() {
            "hour" => Grain::Hour,
            "day" => Grain::Day,
            "week" => Grain::Week,
            "month" => Grain::Month,
            "quarter" => Grain::Quarter,
            "year" => Grain::Year,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeekStart {
    Sunday,
    Monday,
}

impl WeekStart {
    /// The dialect's `week_start_day` after the datasource's and the
    /// query's overrides; else the warehouse's own week, so relative weeks
    /// agree with week truncation; Monday when neither says.
    pub fn of(dialect: &Dialect) -> WeekStart {
        let day = dialect.str("week_start_day").or_else(|_| dialect.str("default_week_start_day"));
        match day.map(|s| s.trim().to_lowercase()) {
            Ok(s) if s == "sunday" => WeekStart::Sunday,
            _ => WeekStart::Monday,
        }
    }
}

/// A half-open span of time. An instant has `start == end` and no grain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Period {
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub grain: Option<Grain>,
}

impl Period {
    pub fn is_instant(&self) -> bool {
        self.grain.is_none()
    }
    fn instant(at: NaiveDateTime) -> Period {
        Period { start: at, end: at, grain: None }
    }
    fn of(at: NaiveDateTime, grain: Grain, week: WeekStart) -> Period {
        let start = floor(at, grain, week);
        Period { start, end: step(start, grain, 1), grain: Some(grain) }
    }
}

/// How far a period comparison moves a filter back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Days(i64),
    Months(i32),
    /// An exact length under a day, or not whole days: `previous_period`
    /// over hours or `/now` instants.
    Seconds(i64),
}

impl Shift {
    /// Roughly how long, for choosing the longer of two moves.
    pub fn approx_seconds(self) -> i64 {
        match self {
            Shift::Days(n) => n * 86_400,
            Shift::Months(n) => n as i64 * 2_629_746,
            Shift::Seconds(n) => n,
        }
    }
}

thread_local! {
    static NOW: Cell<Option<NaiveDateTime>> = const { Cell::new(None) };
}

/// The planner's "now": UTC, or the instant a test fixed with [`with_now`].
pub fn now() -> NaiveDateTime {
    NOW.with(|n| n.get()).unwrap_or_else(|| chrono::Utc::now().naive_utc())
}

/// Run `f` with "now" fixed, for tests that plan relative dates.
pub fn with_now<T>(at: NaiveDateTime, f: impl FnOnce() -> T) -> T {
    let before = NOW.with(|n| n.replace(Some(at)));
    let out = f();
    NOW.with(|n| n.set(before));
    out
}

fn relative_re() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*(\d{1,3})([hdwmqy])(?:/(now|[hdwmqy]))?\s*$").unwrap());
    &RE
}

/// Whether the value is relative (`28d`, `1m/d`, `24h/now`).
pub fn is_dynamic(value: &str) -> bool {
    relative_re().is_match(value)
}

/// The period a value stands for, or None when it is not a date.
pub fn period(value: &str, week: WeekStart) -> Option<Period> {
    if let Some(c) = relative_re().captures(&value.to_lowercase()) {
        let n: i32 = c[1].parse().ok()?;
        let unit = Grain::from_letter(&c[2])?;
        let at = back(now(), unit, n);
        return Some(match c.get(3).map(|m| m.as_str()) {
            Some("now") => Period::instant(at),
            Some(g) => Period::of(at, Grain::from_letter(g)?, week),
            None => Period::of(at, unit, week),
        });
    }
    let (dt, has_time) = parse_fixed_with_time(value)?;
    Some(if has_time { Period::instant(dt) } else { Period::of(dt, Grain::Day, week) })
}

/// `now` moved back `n` units: hours and days exactly, weeks as seven
/// days, months, quarters and years as calendar months.
fn back(now: NaiveDateTime, unit: Grain, n: i32) -> NaiveDateTime {
    match unit {
        Grain::Hour => now - Duration::hours(n as i64),
        Grain::Day => now - Duration::days(n as i64),
        Grain::Week => now - Duration::weeks(n as i64),
        Grain::Month => shift_months(now, -n),
        Grain::Quarter => shift_months(now, -3 * n),
        Grain::Year => shift_months(now, -12 * n),
    }
}

/// The start of the grain's period holding `at`.
pub fn floor(at: NaiveDateTime, grain: Grain, week: WeekStart) -> NaiveDateTime {
    let d = at.date();
    let day = match grain {
        Grain::Hour => return at.date().and_hms_opt(at.hour(), 0, 0).unwrap(),
        Grain::Day => d,
        Grain::Week => {
            let back = match week {
                WeekStart::Monday => d.weekday().num_days_from_monday(),
                WeekStart::Sunday => d.weekday().num_days_from_sunday(),
            };
            d - Duration::days(back as i64)
        }
        Grain::Month => NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap(),
        Grain::Quarter => NaiveDate::from_ymd_opt(d.year(), (d.month() - 1) / 3 * 3 + 1, 1).unwrap(),
        Grain::Year => NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap(),
    };
    day.and_time(NaiveTime::MIN)
}

/// `n` periods of the grain after `at`.
fn step(at: NaiveDateTime, grain: Grain, n: i32) -> NaiveDateTime {
    match grain {
        Grain::Hour => at + Duration::hours(n as i64),
        Grain::Day => at + Duration::days(n as i64),
        Grain::Week => at + Duration::weeks(n as i64),
        Grain::Month => shift_months(at, n),
        Grain::Quarter => shift_months(at, 3 * n),
        Grain::Year => shift_months(at, 12 * n),
    }
}

/// Calendar months, the day clamped to the target month's length.
pub fn shift_months(dt: NaiveDateTime, months: i32) -> NaiveDateTime {
    let total = dt.year() * 12 + dt.month() as i32 - 1 + months;
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
    let d = dt.day().min(days_in_month(y, m));
    NaiveDate::from_ymd_opt(y, m, d).unwrap().and_time(dt.time())
}

fn days_in_month(y: i32, m: u32) -> u32 {
    let next = if m == 12 { NaiveDate::from_ymd_opt(y + 1, 1, 1) } else { NaiveDate::from_ymd_opt(y, m + 1, 1) }.unwrap();
    (next - Duration::days(1)).day()
}

pub(crate) fn shift_instant(at: NaiveDateTime, s: Shift) -> NaiveDateTime {
    match s {
        Shift::Days(n) => at - Duration::days(n),
        Shift::Months(n) => shift_months(at, -n),
        Shift::Seconds(n) => at - Duration::seconds(n),
    }
}

/// A period moved back. The start moves with its day clamped; an end
/// moves as the last day it includes, so a clamp cannot drop a day, and a
/// month's last day stays the last day of its month.
pub fn shift_period(p: Period, s: Shift) -> Period {
    let start = shift_instant(p.start, s);
    if p.is_instant() {
        return Period::instant(start);
    }
    let end = match (s, p.grain) {
        (Shift::Months(_), Some(g)) if g >= Grain::Day && p.end.time() == NaiveTime::MIN => {
            let last = p.end - Duration::days(1);
            let moved = shift_instant(last, s);
            let moved = if last.day() == days_in_month(last.year(), last.month()) {
                NaiveDate::from_ymd_opt(moved.year(), moved.month(), days_in_month(moved.year(), moved.month()))
                    .unwrap()
                    .and_time(NaiveTime::MIN)
            } else {
                moved
            };
            moved + Duration::days(1)
        }
        _ => shift_instant(p.end, s),
    };
    Period { start, end, grain: p.grain }
}

/// The subset of `DateTime.parse` the goldens use: the value and whether
/// it named a time of day.
fn parse_fixed_with_time(value: &str) -> Option<(NaiveDateTime, bool)> {
    let v = value.trim();
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y/%m/%d %H:%M:%S"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(v, fmt) {
            return Some((dt, true));
        }
    }
    for fmt in ["%Y-%m-%d", "%Y/%m/%d", "%d-%m-%Y", "%b %d %Y", "%B %d %Y", "%d %b %Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(v, fmt) {
            return Some((d.and_time(NaiveTime::MIN), false));
        }
    }
    None
}

pub fn parse_fixed(value: &str) -> Option<NaiveDateTime> {
    parse_fixed_with_time(value).map(|(dt, _)| dt)
}

/// The field's finest declared grain when it is coarser than a day: an
/// `order_month` column holds month starts, so a bound rounds to months.
pub fn field_grain(field: &Field) -> Option<Grain> {
    let finest = field.grains.iter().filter_map(|g| Grain::from_name(g)).min()?;
    (finest > Grain::Day).then_some(finest)
}

/// A period widened to whole periods of a coarse field's grain.
fn round_to(p: Period, grain: Grain, week: WeekStart) -> Period {
    let start = floor(p.start, grain, week);
    let end_floor = floor(p.end, grain, week);
    let end = if p.is_instant() || end_floor == p.end { end_floor } else { step(end_floor, grain, 1) };
    let end = if p.is_instant() { step(start, grain, 1) } else { end };
    Period { start, end, grain: Some(grain) }
}

/// The value as a period for this field, moved back by `shift`.
pub fn resolve(dialect: &Dialect, field: &Field, value: &str, shift: Option<Shift>) -> Result<Period, String> {
    let week = WeekStart::of(dialect);
    let p = period(value, week).ok_or_else(|| format!("cannot parse date {value}"))?;
    let p = match shift {
        Some(s) => shift_period(p, s),
        None => p,
    };
    Ok(match field_grain(field) {
        Some(g) => round_to(p, g, week),
        None => p,
    })
}

/// Past every warehouse's dates: the bound is left off.
fn out_of_range(at: NaiveDateTime) -> bool {
    at.year() > 9999
}

/// A moment as the warehouse's literal: a date when it is midnight, a
/// timestamp when it has a time of day and the field holds one.
pub fn moment_lit(dialect: &Dialect, field: &Field, at: NaiveDateTime) -> Result<String, String> {
    let is_timestamp_field = matches!(field.data_type, Some(DataType::DateTime));
    let rendered = if is_timestamp_field && at.time() != NaiveTime::MIN {
        dialect.timestamp_literal(&at.format(dialect.date_time_format()).to_string())
    } else {
        dialect.date_literal(&at.format(dialect.date_format()).to_string())
    };
    rendered.map_err(|e| e.to_string())
}

/// A comparison operator reads a relative value as the point it starts
/// at, as Looker's `before`/`after` do: `> 1m` is after Nov 1, not after
/// November. The point is its first day, or its first instant below a
/// day. `=` and `between` keep the whole period.
fn as_point(p: Period, relative: bool) -> Period {
    match p.grain {
        Some(g) if relative && g > Grain::Day => Period { start: p.start, end: step(p.start, Grain::Day, 1), grain: Some(Grain::Day) },
        Some(Grain::Hour) if relative => Period::instant(p.start),
        _ => p,
    }
}

/// A DATE column holds days: anything finer is its day.
fn as_days(p: Period) -> Period {
    let start = floor(p.start, Grain::Day, WeekStart::Monday);
    if p.is_instant() {
        return Period { start, end: step(start, Grain::Day, 1), grain: Some(Grain::Day) };
    }
    let end = floor(p.end, Grain::Day, WeekStart::Monday);
    let end = if end == p.end { end } else { step(end, Grain::Day, 1) };
    Period { start, end, grain: Some(p.grain.unwrap_or(Grain::Day).max(Grain::Day)) }
}

/// How `previous_period` moves one `between` or `=` date filter: back by
/// the filter's own length, so the earlier range is as long and ends where
/// this one starts (`docs/previous-period.md` section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodMove {
    pub shift: Shift,
    /// The current range's length.
    pub length: Duration,
}

/// The move for a filter, or None when it has no length: another
/// predicate, an instant, or an empty range.
///
/// 1. Whole calendar months move back that many months.
/// 2. A range from a relative value at week grain or coarser to a point
///    inside a later period ("to date") moves back the fewest whole units
///    of that grain that cover it: QTD moves one quarter.
/// 3. Anything else moves back by its exact length.
pub fn previous_period_move(
    dialect: &Dialect,
    field: &Field,
    predicate: Predicate,
    value: &str,
    value_end: Option<&str>,
) -> Result<Option<PeriodMove>, String> {
    let week = WeekStart::of(dialect);
    let date_column = !matches!(field.data_type, Some(DataType::DateTime));
    let read = |v: &str| -> Result<Period, String> {
        let p = resolve(dialect, field, v, None)?;
        Ok(if date_column { as_days(p) } else { p })
    };
    let (start, end) = match predicate {
        Predicate::Equals => {
            let p = read(value)?;
            if p.is_instant() {
                return Ok(None);
            }
            (p.start, p.end)
        }
        Predicate::Between => {
            let s = read(value)?;
            let e = read(value_end.unwrap_or(""))?;
            (s.start, if e.is_instant() { e.start } else { e.end })
        }
        _ => return Ok(None),
    };
    if end <= start {
        return Ok(None);
    }
    let length = end - start;
    let month_start = |t: NaiveDateTime| t.time() == NaiveTime::MIN && t.day() == 1;
    if month_start(start) && month_start(end) {
        let months = (end.year() * 12 + end.month() as i32) - (start.year() * 12 + start.month() as i32);
        return Ok(Some(PeriodMove { shift: Shift::Months(months), length }));
    }
    if is_dynamic(value) {
        if let Some(g) = period(value, week).and_then(|p| p.grain).filter(|g| *g >= Grain::Week) {
            let mut n = 1;
            while step(start, g, n) < end {
                n += 1;
            }
            let shift = match g {
                Grain::Week => Shift::Days(7 * n as i64),
                Grain::Month => Shift::Months(n),
                Grain::Quarter => Shift::Months(3 * n),
                _ => Shift::Months(12 * n),
            };
            return Ok(Some(PeriodMove { shift, length }));
        }
    }
    let shift = if length.num_seconds() % 86_400 == 0 { Shift::Days(length.num_days()) } else { Shift::Seconds(length.num_seconds()) };
    Ok(Some(PeriodMove { shift, length }))
}

/// A date filter on `x` as SQL (`docs/time-resolution.md` section 3).
///
/// On a DATE column the predicate is written as the user wrote it, with
/// a period's first and last day as the bounds: `= 1m` is `BETWEEN
/// '2026-11-01' AND '2026-11-30'`, `<= 2025-12-11` stays `<=`. On a
/// timestamp column a day's end is the next day's start, so ranges are
/// half-open (`< '2025-12-12'`) and no row of the last day is lost. A
/// value with a time of day keeps its operator on either.
pub fn filter_sql(
    dialect: &Dialect,
    field: &Field,
    x: &str,
    predicate: Predicate,
    value: &str,
    value_end: Option<&str>,
    shift: Option<Shift>,
) -> Result<String, String> {
    use Predicate::*;
    let date_column = !matches!(field.data_type, Some(DataType::DateTime));
    let read = |v: &str, whole: bool| -> Result<Period, String> {
        let p = resolve(dialect, field, v, shift)?;
        let p = if whole { p } else { as_point(p, is_dynamic(v)) };
        Ok(if date_column { as_days(p) } else { p })
    };
    let lit = |at: NaiveDateTime| moment_lit(dialect, field, at);
    let op = |o: &str, at: NaiveDateTime| -> Result<String, String> { Ok(format!("{x} {o} {}", lit(at)?)) };
    // The last day a day-or-coarser period holds.
    let last = |p: Period| p.end - Duration::days(1);
    let whole = matches!(predicate, Equals | DoesNotEqual | Between);
    let p = read(value, whole)?;
    if date_column {
        let single = p.end - p.start == Duration::days(1);
        return Ok(match predicate {
            Equals if single => op("=", p.start)?,
            Equals => format!("{x} BETWEEN {} AND {}", lit(p.start)?, lit(last(p))?),
            DoesNotEqual if single => op("!=", p.start)?,
            DoesNotEqual => format!("({} OR {})", op("<", p.start)?, op(">", last(p))?),
            GreaterThanOrEqualTo => op(">=", p.start)?,
            GreaterThan => op(">", last(p))?,
            LessThan => op("<", p.start)?,
            LessThanOrEqualTo => op("<=", last(p))?,
            Between => {
                let e = read(value_end.unwrap_or(""), true)?;
                format!("{x} BETWEEN {} AND {}", lit(p.start)?, lit(last(e))?)
            }
            other => return Err(format!("{} is not a date predicate", other.name())),
        });
    }
    let ge = |at: NaiveDateTime| -> Result<Option<String>, String> { (!out_of_range(at)).then(|| op(">=", at)).transpose() };
    let lt = |at: NaiveDateTime| -> Result<Option<String>, String> { (!out_of_range(at)).then(|| op("<", at)).transpose() };
    let both = |a: Option<String>, b: Option<String>| match (a, b) {
        (Some(a), Some(b)) => format!("{a} AND {b}"),
        (Some(s), None) | (None, Some(s)) => s,
        (None, None) => "1=1".to_string(),
    };
    Ok(match predicate {
        Equals if p.is_instant() => op("=", p.start)?,
        Equals => both(ge(p.start)?, lt(p.end)?),
        DoesNotEqual if p.is_instant() => op("!=", p.start)?,
        DoesNotEqual => match (lt(p.start)?, ge(p.end)?) {
            (Some(a), Some(b)) => format!("({a} OR {b})"),
            (Some(s), None) | (None, Some(s)) => s,
            (None, None) => "1=0".to_string(),
        },
        GreaterThanOrEqualTo if p.is_instant() => op(">=", p.start)?,
        GreaterThanOrEqualTo => ge(p.start)?.unwrap_or_else(|| "1=0".into()),
        GreaterThan if p.is_instant() => op(">", p.start)?,
        GreaterThan => ge(p.end)?.unwrap_or_else(|| "1=0".into()),
        LessThan if p.is_instant() => op("<", p.start)?,
        LessThan => lt(p.start)?.unwrap_or_else(|| "1=1".into()),
        LessThanOrEqualTo if p.is_instant() => op("<=", p.start)?,
        LessThanOrEqualTo => lt(p.end)?.unwrap_or_else(|| "1=1".into()),
        Between => {
            let e = read(value_end.unwrap_or(""), true)?;
            let upper = if e.is_instant() { Some(op("<=", e.start)?) } else { lt(e.end)? };
            both(ge(p.start)?, upper)
        }
        other => return Err(format!("{} is not a date predicate", other.name())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }
    fn day(s: &str) -> NaiveDateTime {
        at(&format!("{s} 00:00:00"))
    }
    const NOW: &str = "2026-12-02 14:30:00";
    fn p(v: &str, w: WeekStart) -> Period {
        with_now(at(NOW), || period(v, w).unwrap())
    }
    fn span(v: &str) -> (NaiveDateTime, NaiveDateTime) {
        let x = p(v, WeekStart::Monday);
        (x.start, x.end)
    }

    #[test]
    fn relative_values_are_whole_periods() {
        assert_eq!(span("0d"), (day("2026-12-02"), day("2026-12-03")));
        assert_eq!(span("1d"), (day("2026-12-01"), day("2026-12-02")));
        assert_eq!(span("30d"), (day("2026-11-02"), day("2026-11-03")));
        assert_eq!(span("0w"), (day("2026-11-30"), day("2026-12-07")));
        assert_eq!(span("1w"), (day("2026-11-23"), day("2026-11-30")));
        let sunday = p("1w", WeekStart::Sunday);
        assert_eq!((sunday.start, sunday.end), (day("2026-11-22"), day("2026-11-29")));
        assert_eq!(span("0m"), (day("2026-12-01"), day("2027-01-01")));
        assert_eq!(span("1m"), (day("2026-11-01"), day("2026-12-01")));
        assert_eq!(span("1m/d"), (day("2026-11-02"), day("2026-11-03")));
        assert_eq!(span("1q"), (day("2026-07-01"), day("2026-10-01")));
        assert_eq!(span("1y"), (day("2025-01-01"), day("2026-01-01")));
        assert_eq!(span("1y/m"), (day("2025-12-01"), day("2026-01-01")));
        assert_eq!(span("24h"), (at("2026-12-01 14:00:00"), at("2026-12-01 15:00:00")));
        assert!(p("24h/now", WeekStart::Monday).is_instant());
        assert_eq!(span("30d/now").0, at("2026-11-02 14:30:00"));
    }

    #[test]
    fn quarters_step_by_calendar_months() {
        let q = with_now(at("2026-03-25 00:00:00"), || period("8q", WeekStart::Monday).unwrap());
        assert_eq!((q.start, q.end), (day("2024-01-01"), day("2024-04-01")));
    }

    #[test]
    fn fixed_dates_are_days_and_timestamps_instants() {
        assert_eq!(span("2026-11-15"), (day("2026-11-15"), day("2026-11-16")));
        assert_eq!(span("2026/11/15"), (day("2026-11-15"), day("2026-11-16")));
        assert!(p("2026-11-15 10:00:00", WeekStart::Monday).is_instant());
        assert!(period("hello", WeekStart::Monday).is_none());
        assert!(!is_dynamic("2026-11-01") && !is_dynamic("last 28d") && is_dynamic("28D") && is_dynamic("1m/d"));
        assert!(!is_dynamic("1m@d"), "the snap suffix is a slash");
    }

    #[test]
    fn a_shifted_end_keeps_its_last_day() {
        let days = |s: &str, e: &str| Period { start: day(s), end: day(e), grain: Some(Grain::Day) };
        // November back a month is October, through the 31st.
        let oct = shift_period(Period { start: day("2026-11-01"), end: day("2026-12-01"), grain: Some(Grain::Month) }, Shift::Months(1));
        assert_eq!((oct.start, oct.end), (day("2026-10-01"), day("2026-11-01")));
        // Through Mar 30 back a month is through Feb 28, not Feb 27.
        let feb = shift_period(days("2026-03-01", "2026-03-31"), Shift::Months(1));
        assert_eq!((feb.start, feb.end), (day("2026-02-01"), day("2026-03-01")));
        // Through Feb 29 2024 back a year is through Feb 28 2023.
        let leap = shift_period(days("2024-02-01", "2024-03-01"), Shift::Months(12));
        assert_eq!(leap.end, day("2023-03-01"));
        // Retail: 364 days keeps the weekday.
        let wk = shift_period(days("2026-11-30", "2026-12-03"), Shift::Days(364));
        assert_eq!((wk.start, wk.end), (day("2025-12-01"), day("2025-12-04")));
    }

    fn field(t: DataType) -> Field {
        Field::measure(1, "d".into(), "d".into(), Some(t))
    }

    /// `docs/time-resolution.md` section 4, on Postgres, both column types.
    #[test]
    fn the_expected_results_table() {
        let dialects = zsql_dialect::Dialects::builtin();
        let pg = dialects.get("postgres").unwrap();
        let sql = |t: DataType, pred: Predicate, v: &str, e: Option<&str>| {
            with_now(at(NOW), || filter_sql(&pg, &field(t), "x", pred, v, e, None).unwrap()).replace("::DATE", "")
        };
        use DataType::{Date as D, DateTime as T};
        use Predicate::*;
        let cases: &[(Predicate, &str, Option<&str>, &str, &str)] = &[
            (Equals, "1m", None, "x BETWEEN '2026-11-01' AND '2026-11-30'", "x >= '2026-11-01' AND x < '2026-12-01'"),
            (Between, "1m", Some("1m"), "x BETWEEN '2026-11-01' AND '2026-11-30'", "x >= '2026-11-01' AND x < '2026-12-01'"),
            (Between, "3m", Some("1m"), "x BETWEEN '2026-09-01' AND '2026-11-30'", "x >= '2026-09-01' AND x < '2026-12-01'"),
            (GreaterThanOrEqualTo, "1m", None, "x >= '2026-11-01'", "x >= '2026-11-01'"),
            (GreaterThan, "1m", None, "x > '2026-11-01'", "x >= '2026-11-02'"),
            (LessThan, "1m", None, "x < '2026-11-01'", "x < '2026-11-01'"),
            (LessThanOrEqualTo, "1m", None, "x <= '2026-11-01'", "x < '2026-11-02'"),
            (Equals, "0d", None, "x = '2026-12-02'", "x >= '2026-12-02' AND x < '2026-12-03'"),
            (Equals, "1d", None, "x = '2026-12-01'", "x >= '2026-12-01' AND x < '2026-12-02'"),
            (GreaterThanOrEqualTo, "30d", None, "x >= '2026-11-02'", "x >= '2026-11-02'"),
            (GreaterThanOrEqualTo, "30d/now", None, "x >= '2026-11-02'", "x >= '2026-11-02 14:30:00'::TIMESTAMP"),
            (GreaterThanOrEqualTo, "24h", None, "x >= '2026-12-01'", "x >= '2026-12-01 14:00:00'::TIMESTAMP"),
            (Equals, "1w", None, "x BETWEEN '2026-11-23' AND '2026-11-29'", "x >= '2026-11-23' AND x < '2026-11-30'"),
            (Equals, "1m/d", None, "x = '2026-11-02'", "x >= '2026-11-02' AND x < '2026-11-03'"),
            (Equals, "1q", None, "x BETWEEN '2026-07-01' AND '2026-09-30'", "x >= '2026-07-01' AND x < '2026-10-01'"),
            (Equals, "1y", None, "x BETWEEN '2025-01-01' AND '2025-12-31'", "x >= '2025-01-01' AND x < '2026-01-01'"),
            (LessThanOrEqualTo, "1y", None, "x <= '2025-01-01'", "x < '2025-01-02'"),
            (Between, "1y/m", Some("1y/d"), "x BETWEEN '2025-12-01' AND '2025-12-02'", "x >= '2025-12-01' AND x < '2025-12-03'"),
            (DoesNotEqual, "1m", None, "(x < '2026-11-01' OR x > '2026-11-30')", "(x < '2026-11-01' OR x >= '2026-12-01')"),
            (Equals, "2025-12-11", None, "x = '2025-12-11'", "x >= '2025-12-11' AND x < '2025-12-12'"),
            (LessThanOrEqualTo, "2025-12-11", None, "x <= '2025-12-11'", "x < '2025-12-12'"),
            (GreaterThan, "2025-12-11", None, "x > '2025-12-11'", "x >= '2025-12-12'"),
            (
                Between,
                "2025-12-01",
                Some("2025-12-11"),
                "x BETWEEN '2025-12-01' AND '2025-12-11'",
                "x >= '2025-12-01' AND x < '2025-12-12'",
            ),
            (LessThanOrEqualTo, "2025-12-11 10:00:00", None, "x <= '2025-12-11'", "x <= '2025-12-11 10:00:00'::TIMESTAMP"),
            (
                Between,
                "2025-12-01",
                Some("2025-12-11 10:00:00"),
                "x BETWEEN '2025-12-01' AND '2025-12-11'",
                "x >= '2025-12-01' AND x <= '2025-12-11 10:00:00'::TIMESTAMP",
            ),
        ];
        for (pred, v, e, date, ts) in cases {
            assert_eq!(&sql(D, *pred, v, *e), date, "DATE {} {v} {e:?}", pred.name());
            assert_eq!(&sql(T, *pred, v, *e), ts, "TIMESTAMP {} {v} {e:?}", pred.name());
        }
    }

    #[test]
    fn weeks_follow_the_dialect_setting() {
        let dialects = zsql_dialect::Dialects::builtin();
        let pg = dialects.get("postgres").unwrap();
        let sunday = serde_json::Value::String("sunday".into());
        let pg_sunday = pg.with_overrides([("week_start_day", &sunday)]);
        let sql =
            |d: &Dialect| with_now(at(NOW), || filter_sql(d, &field(DataType::Date), "x", Predicate::Equals, "1w", None, None).unwrap());
        assert!(sql(&pg).contains("'2026-11-23'"), "{}", sql(&pg));
        assert!(sql(&pg_sunday).contains("'2026-11-22'"), "{}", sql(&pg_sunday));
    }

    /// BigQuery compares a typed DATE literal with neither TIMESTAMP nor
    /// DATETIME, and the model cannot say which of the two a column is: an
    /// untyped string is coerced to whichever it is (checked on BigQuery).
    #[test]
    fn bigquery_bounds_are_untyped_strings() {
        let dialects = zsql_dialect::Dialects::builtin();
        let bq = dialects.get("bigquery").unwrap();
        let sql = |t, v| with_now(at(NOW), || filter_sql(&bq, &field(t), "x", Predicate::Equals, v, None, None).unwrap());
        assert_eq!(sql(DataType::DateTime, "1m"), "x >= '2026-11-01' AND x < '2026-12-01'");
        assert_eq!(sql(DataType::Date, "1m"), "x BETWEEN '2026-11-01' AND '2026-11-30'");
        assert!(!sql(DataType::DateTime, "2h").contains("TIMESTAMP"), "{}", sql(DataType::DateTime, "2h"));
    }

    #[test]
    fn a_comparison_moves_the_period() {
        let dialects = zsql_dialect::Dialects::builtin();
        let pg = dialects.get("postgres").unwrap();
        let s = with_now(at(NOW), || {
            filter_sql(&pg, &field(DataType::Date), "x", Predicate::Between, "0m", Some("0d"), Some(Shift::Months(12))).unwrap()
        });
        assert_eq!(s.replace("::DATE", ""), "x BETWEEN '2025-12-01' AND '2025-12-02'");
    }

    #[test]
    fn a_month_grain_field_rounds_to_months() {
        let dialects = zsql_dialect::Dialects::builtin();
        let pg = dialects.get("postgres").unwrap();
        let mut f = field(DataType::Date);
        f.grains = vec!["month".into(), "quarter".into(), "year".into()];
        let s = with_now(at(NOW), || filter_sql(&pg, &f, "x", Predicate::GreaterThanOrEqualTo, "30d", None, None).unwrap());
        assert_eq!(s.replace("::DATE", ""), "x >= '2026-11-01'");
    }

    /// `docs/previous-period.md` section 2, today 2026-12-14.
    #[test]
    fn previous_period_moves_each_filter_by_its_own_length() {
        let dialects = zsql_dialect::Dialects::builtin();
        let pg = dialects.get("postgres").unwrap();
        let earlier = |pred: Predicate, v: &str, e: Option<&str>| -> String {
            with_now(at("2026-12-14 09:00:00"), || {
                let f = field(DataType::Date);
                let m = previous_period_move(&pg, &f, pred, v, e).unwrap().expect("a move");
                filter_sql(&pg, &f, "x", pred, v, e, Some(m.shift)).unwrap().replace("::DATE", "")
            })
        };
        use Predicate::{Between as B, Equals as E};
        assert_eq!(earlier(B, "28d", Some("1d")), "x BETWEEN '2026-10-19' AND '2026-11-15'");
        assert_eq!(earlier(B, "2026-03-03", Some("2026-04-17")), "x BETWEEN '2026-01-16' AND '2026-03-02'");
        assert_eq!(earlier(E, "0q", None), "x BETWEEN '2026-07-01' AND '2026-09-30'");
        assert_eq!(earlier(E, "1m", None), "x BETWEEN '2026-10-01' AND '2026-10-31'");
        assert_eq!(earlier(B, "12m", Some("1m")), "x BETWEEN '2024-12-01' AND '2025-11-30'");
        assert_eq!(earlier(B, "0q", Some("0d")), "x BETWEEN '2026-07-01' AND '2026-09-14'");
        assert_eq!(earlier(B, "0m", Some("0d")), "x BETWEEN '2026-11-01' AND '2026-11-14'");
        assert_eq!(earlier(B, "2m", Some("0d")), "x BETWEEN '2026-07-01' AND '2026-09-14'");
        assert_eq!(earlier(E, "2026-11-15", None), "x = '2026-11-14'");
        assert_eq!(earlier(B, "2024-03-01", Some("2024-03-31")), "x BETWEEN '2024-02-01' AND '2024-02-29'");
        assert_eq!(earlier(B, "2024-03-01", Some("2024-03-28")), "x BETWEEN '2024-02-02' AND '2024-02-29'");
        // A fixed range keeps the length rule even when it starts a quarter.
        assert_eq!(earlier(B, "2026-10-01", Some("2026-12-14")), "x BETWEEN '2026-07-18' AND '2026-09-30'");
        let none = with_now(at("2026-12-14 09:00:00"), || {
            previous_period_move(&pg, &field(DataType::Date), Predicate::GreaterThanOrEqualTo, "28d", None).unwrap()
        });
        assert!(none.is_none());
    }
}
