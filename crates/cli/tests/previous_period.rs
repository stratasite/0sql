//! End-to-end DuckDB tests for `docs/previous-period.md`:
//! - `previous_period` on a number: each date filter moves back by its own length
//! - the same at day grain, bucket for bucket, and its percent change
//! - `mom` at day and week grain moves 28 days: no collisions, whole weeks
//! - temporalize over `lod: exclude` (a bare date excludes the projected day):
//!   the trend, the whole-period headline and the earlier headline in one query
//! - warnings in place of refusals
//!
//! Every day of 2026 has one row whose revenue is its day of the year, so
//! a range's sum is a sum of consecutive integers.

use duckdb::Connection;
use serde_json::{json, Value};
use std::sync::OnceLock;
use zsql_core::{Model, SqlRequest, SqlResponse};
use zsql_dialect::Dialects;

fn dialects() -> &'static Dialects {
    static D: OnceLock<Dialects> = OnceLock::new();
    D.get_or_init(Dialects::builtin)
}

fn model() -> &'static Model {
    static M: OnceLock<Model> = OnceLock::new();
    M.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("zsql-duck-pp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("project.yml"), "name: PP\nuid: pp\nproduction_branch: main\n").unwrap();
        std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
        std::fs::write(
            dir.join("models/tbl.sales.yml"),
            r#"name: Sales
physical_name: sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: dimension
    name: Order Date
    data_type: date
    expression: order_date
  - type: dimension
    name: Order Month
    data_type: date
    grains: [month]
    expression: date_trunc('month', order_date)
  - type: dimension
    name: Ordered At
    data_type: date_time
    grains: [hour, day, week, month, quarter, year]
    expression: CAST(order_date AS TIMESTAMP)
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
"#,
        )
        .unwrap();
        let loaded = zsql_project::load(&dir, dialects()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        Model::from_loaded("pp", "main", loaded, dialects()).unwrap()
    })
}

fn plan(spec: Value) -> SqlResponse {
    model().sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &|_| Ok(())).unwrap()
}

fn conn() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE sales (category VARCHAR, order_date DATE, revenue DOUBLE);
         INSERT INTO sales
         SELECT 'Books', d::DATE, extract(doy FROM d) FROM generate_series(DATE '2026-01-01', DATE '2026-12-31', INTERVAL 1 DAY) t(d);",
    )
    .unwrap();
    c
}

/// Every row, each column as an optional number or text.
fn rows(sql: &str) -> Vec<Vec<Value>> {
    let c = conn();
    let mut stmt = c.prepare(sql).unwrap();
    let mut out = Vec::new();
    let mut q = stmt.query([]).unwrap();
    while let Some(r) = q.next().unwrap() {
        let n = r.as_ref().column_count();
        let mut row = Vec::new();
        for i in 0..n {
            let v: duckdb::types::Value = r.get(i).unwrap();
            row.push(match v {
                duckdb::types::Value::Null => Value::Null,
                duckdb::types::Value::Double(d) => json!(d),
                duckdb::types::Value::Float(d) => json!(d),
                duckdb::types::Value::BigInt(d) => json!(d as f64),
                duckdb::types::Value::Int(d) => json!(d as f64),
                duckdb::types::Value::HugeInt(d) => json!(d as f64),
                duckdb::types::Value::Decimal(d) => json!(d.to_string().parse::<f64>().unwrap()),
                other => json!(format!("{other:?}")),
            });
        }
        out.push(row);
    }
    out
}

/// Day of the year of a 2026 date.
fn doy(m: u32, d: u32) -> f64 {
    let before = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    (before[m as usize - 1] + d) as f64
}

fn sum(from: f64, to: f64) -> f64 {
    (from as i64..=to as i64).sum::<i64>() as f64
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn between(from: &str, to: &str) -> Value {
    json!([{"field": "Order Date", "predicate": "between", "value": from, "value_end": to}])
}

#[test]
fn a_number_compares_with_the_range_of_the_same_length_before_it() {
    let r = plan(json!({
        "projections": [
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]},
            {"field": "Revenue", "alias": "Change", "decorators": [{"type": "temporalize", "transform": "previous_period", "percent_change": true}]}
        ],
        "filters": between("2026-03-03", "2026-04-17")
    }));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let got = rows(&r.sql);
    // Mar 3 – Apr 17 is 46 days; the 46 before it are Jan 16 – Mar 2.
    let current = sum(doy(3, 3), doy(4, 17));
    let before = sum(doy(1, 16), doy(3, 2));
    assert_eq!(num(&got[0][0]), current, "{}", r.sql);
    assert_eq!(num(&got[0][1]), before, "{}", r.sql);
    assert!((num(&got[0][2]) - (current - before) / before).abs() < 1e-9, "{}", r.sql);
}

#[test]
fn whole_months_and_to_date_ranges_move_by_their_calendar_unit() {
    // Q2 whole: the previous quarter.
    let q = plan(json!({
        "projections": [{"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}],
        "filters": between("2026-04-01", "2026-06-30")
    }));
    assert_eq!(num(&rows(&q.sql)[0][0]), sum(doy(1, 1), doy(3, 31)), "{}", q.sql);
}

#[test]
fn by_day_each_day_meets_the_day_one_length_earlier() {
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}], "order_by": "asc"},
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ],
        "filters": between("2026-11-16", "2026-12-13")
    }));
    let got = rows(&r.sql);
    let full: Vec<_> = got.iter().filter(|row| !row[1].is_null()).collect();
    assert_eq!(full.len(), 28, "{}", r.sql);
    for row in full {
        assert_eq!(num(&row[2]), num(&row[1]) - 28.0, "{}", r.sql);
    }
}

#[test]
fn mom_at_day_grain_moves_28_days_without_collisions() {
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}], "order_by": "asc"},
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "month_over_month"}]}
        ],
        "filters": between("2026-04-01", "2026-04-30")
    }));
    let got = rows(&r.sql);
    let full: Vec<_> = got.iter().filter(|row| !row[1].is_null()).collect();
    assert_eq!(full.len(), 30, "{}", r.sql);
    for row in full {
        assert_eq!(num(&row[2]), num(&row[1]) - 28.0, "{}", r.sql);
    }
}

#[test]
fn mom_at_week_grain_compares_whole_weeks() {
    // Nov 2 – 29 2026 is four whole weeks, Monday to Sunday.
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "week"}], "order_by": "asc"},
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "month_over_month"}]}
        ],
        "filters": between("2026-11-02", "2026-11-29")
    }));
    let got = rows(&r.sql);
    let full: Vec<_> = got.iter().filter(|row| !row[1].is_null()).collect();
    assert_eq!(full.len(), 4, "{}", r.sql);
    for row in full {
        assert_eq!(num(&row[2]), num(&row[1]) - 7.0 * 28.0, "{}", r.sql);
    }
}

#[test]
fn trend_headline_and_earlier_headline_come_from_one_query() {
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}], "order_by": "asc"},
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Headline", "lod": {"exclude": ["Order Date"]}},
            {
                "field": "Revenue", "alias": "Headline Before", "lod": {"exclude": ["Order Date"]},
                "decorators": [{"type": "temporalize", "transform": "previous_period"}]
            },
            {
                "field": "Revenue", "alias": "Headline Change", "lod": {"exclude": ["Order Date"]},
                "decorators": [{"type": "temporalize", "transform": "previous_period", "percent_change": true}]
            }
        ],
        "filters": between("2026-11-16", "2026-12-13")
    }));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let got = rows(&r.sql);
    assert_eq!(got.len(), 28, "{}", r.sql);
    let headline = sum(doy(11, 16), doy(12, 13));
    let before = sum(doy(10, 19), doy(11, 15));
    for row in &got {
        assert_eq!(num(&row[2]), headline, "{}", r.sql);
        assert_eq!(num(&row[3]), before, "{}", r.sql);
        assert!((num(&row[4]) - (headline - before) / before).abs() < 1e-9, "{}", r.sql);
    }
}

#[test]
fn a_comparison_with_nothing_to_move_is_null_with_a_warning() {
    let r = plan(json!({
        "projections": [
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ],
        "filters": [{"field": "Order Date", "predicate": "greater_than_or_equal_to", "value": "2026-12-01"}]
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_without_dates"]);
    assert_eq!(r.warnings[0].projection.as_deref(), Some("Before"));
    let got = rows(&r.sql);
    assert!(got[0][1].is_null(), "{}", r.sql);

    let r = plan(json!({
        "projections": [
            {"field": "Revenue"},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "year_over_year"}]}
        ]
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_without_dates"]);
    assert!(rows(&r.sql)[0][1].is_null(), "{}", r.sql);
}

#[test]
fn a_move_that_would_split_buckets_falls_back_with_a_warning() {
    // 28 days by month: one month instead.
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ],
        "filters": between("2026-11-16", "2026-12-13")
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_moved_by_months"]);
    assert!(r.sql.contains("'2026-10-16'") && r.sql.contains("'2026-11-13'"), "{}", r.sql);
}

#[test]
fn an_unmovable_filter_beside_a_movable_one_is_named() {
    let r = plan(json!({
        "projections": [
            {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ],
        "filters": [
            {"field": "Order Date", "predicate": "between", "value": "2026-11-16", "value_end": "2026-12-13"},
            {"field": "Order Date", "predicate": "does_not_equal", "value": "2026-11-20"}
        ]
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_filter_not_moved"]);
}

#[test]
fn an_exclusion_at_a_grain_not_projected_is_a_warning() {
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}]},
            {"field": "Revenue", "alias": "Headline", "lod": {"exclude": [{"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]}]}}
        ],
        "filters": between("2026-11-16", "2026-12-13")
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["lod_dimension_not_projected"]);
}

#[test]
fn warnings_are_always_in_the_answer() {
    let r = plan(json!({"projections": [{"field": "Revenue"}]}));
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["warnings"], json!([]));
}

#[test]
fn the_comparison_grain_is_the_first_projected_date() {
    let yoy = |date: Value| {
        plan(json!({
            "projections": [date, {"field": "Revenue", "alias": "Before", "decorators": [{"type": "temporalize", "transform": "year_over_year"}]}],
            "filters": between("2026-11-01", "2026-11-30")
        }))
        .sql
    };
    // A bare field declared at month grain is month grain: twelve months.
    let month = yoy(json!({"field": "Order Month"}));
    assert!(month.contains("'2025-11-01'") && month.contains("interval 1 year"), "{month}");
    // Hour grain is fine grain: 364 days.
    let hour = yoy(json!({"field": "Ordered At", "decorators": [{"type": "truncate", "grain": "hour"}]}));
    assert!(hour.contains("interval 364 day"), "{hour}");
}

/// A spec with a trend at `grain` (or none), the whole-period figure with
/// the date excluded, and its comparison under `transform`. With no trend
/// there is nothing to exclude, so the measures are plain.
fn headline(grain: Option<&str>, transform: &str, filters: Value) -> Value {
    let lod = if grain.is_some() { json!({"exclude": ["Order Date"]}) } else { Value::Null };
    let mut p = vec![];
    if let Some(g) = grain {
        p.push(json!({"field": "Order Date", "decorators": [{"type": "truncate", "grain": g}], "order_by": "asc"}));
    }
    p.push(json!({"field": "Revenue", "alias": "Now", "lod": lod}));
    p.push(json!({"field": "Revenue", "alias": "Earlier", "lod": lod, "decorators": [{"type": "temporalize", "transform": transform}]}));
    json!({"projections": p, "filters": filters})
}

#[test]
fn an_excluded_comparison_moves_as_if_no_date_were_projected() {
    // Ranges whose calendar move and retail move differ.
    let cases = [
        // A whole month: the month before, not 28 days.
        (("2026-11-01", "2026-11-30"), sum(doy(10, 1), doy(10, 31))),
        // A whole quarter: the quarter before, not 91 days.
        (("2026-07-01", "2026-09-30"), sum(doy(4, 1), doy(6, 30))),
        // Six whole months: Dec 2025 – May 2026 (2025 has no rows).
        (("2026-06-01", "2026-11-30"), sum(doy(1, 1), doy(5, 31))),
        // 75 days: the 75 before, with no rounding to weeks or months.
        (("2026-10-01", "2026-12-14"), sum(doy(7, 18), doy(9, 30))),
    ];
    for ((from, to), expected) in cases {
        for grain in [None, Some("day"), Some("week"), Some("month")] {
            let r = plan(headline(grain, "previous_period", between(from, to)));
            assert!(r.warnings.is_empty(), "{from}..{to} by {grain:?}: {:?}\n{}", r.warnings, r.sql);
            let got = rows(&r.sql);
            let col = if grain.is_some() { 2 } else { 1 };
            for row in &got {
                assert_eq!(num(&row[col]), expected, "{from}..{to} by {grain:?}\n{}", r.sql);
            }
        }
    }
}

#[test]
fn an_excluded_year_over_year_is_twelve_months_at_any_trend() {
    for grain in [None, Some("day"), Some("week"), Some("month")] {
        let r = plan(headline(grain, "year_over_year", between("2026-11-01", "2026-11-30")));
        assert!(r.warnings.is_empty(), "{grain:?}: {:?}", r.warnings);
        assert!(r.sql.contains("'2025-11-01'") && r.sql.contains("'2025-11-30'"), "{grain:?}\n{}", r.sql);
        assert!(!r.sql.contains("364"), "{grain:?}\n{}", r.sql);
    }
}

#[test]
fn an_excluded_comparison_with_no_date_filter_is_null() {
    let r = plan(headline(Some("day"), "previous_period", json!([])));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_without_dates"], "{}", r.sql);
    assert_eq!(r.warnings[0].projection.as_deref(), Some("Earlier"));
    for row in rows(&r.sql) {
        assert!(row[2].is_null(), "{}", r.sql);
    }
}

#[test]
fn another_measures_own_date_filter_gives_a_comparison_nothing_to_move() {
    let r = plan(json!({
        "projections": [
            {"field": "Revenue", "alias": "November", "filters": between("2026-11-01", "2026-11-30")},
            {"field": "Revenue", "alias": "Earlier", "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ]
    }));
    assert_eq!(r.warnings.iter().map(|w| w.code.as_str()).collect::<Vec<_>>(), ["comparison_without_dates"], "{}", r.sql);
    let got = rows(&r.sql);
    assert_eq!(num(&got[0][0]), sum(doy(11, 1), doy(11, 30)), "{}", r.sql);
    assert!(got[0][1].is_null(), "{}", r.sql);
}

#[test]
fn a_measures_own_date_filter_moves_its_own_comparison() {
    let r = plan(json!({
        "projections": [
            {"field": "Revenue", "alias": "Earlier", "filters": between("2026-11-01", "2026-11-30"),
             "decorators": [{"type": "temporalize", "transform": "previous_period"}]}
        ]
    }));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(num(&rows(&r.sql)[0][0]), sum(doy(10, 1), doy(10, 31)), "{}", r.sql);
}

#[test]
fn an_included_comparison_keeps_the_trends_retail_move() {
    let r = plan(json!({
        "projections": [
            {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}], "order_by": "asc"},
            {"calculation": true, "alias": "Now", "sql": "sum([Revenue])", "lod": {"include": ["Category"]}},
            {"calculation": true, "alias": "Earlier", "sql": "sum([Revenue])", "lod": {"include": ["Category"]},
             "decorators": [{"type": "temporalize", "transform": "month_over_month"}]}
        ],
        "filters": between("2026-04-01", "2026-04-30")
    }));
    let got = rows(&r.sql);
    let full: Vec<_> = got.iter().filter(|row| !row[1].is_null()).collect();
    assert_eq!(full.len(), 30, "{}", r.sql);
    for row in full {
        assert_eq!(num(&row[2]), num(&row[1]) - 28.0, "{}", r.sql);
    }
}
