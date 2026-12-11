//! Totals and subtotals (docs/totals.md): a spec's `totals` lowers to
//! levels, each the dimension projections it keeps, and goes back out as
//! lists.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;
use zsql_spec::Query;

fn tpcds() -> &'static SemanticModel {
    static MODEL: OnceLock<SemanticModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
        let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
        SemanticModel::build(loaded.snapshot).unwrap()
    })
}

fn lower(spec: Value) -> Result<Query, String> {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    zsql_spec::lower(&spec, tpcds(), &base).map_err(|e| e.to_string())
}

/// Category, Class and month of Date by Store Sales Price, with `totals`.
fn spec(totals: Value) -> Value {
    json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Item Class", "alias": "Class"},
            {"field": "Store Sales Price"},
            {"field": "Date", "decorators": [{"type": "truncate", "grain": "month"}]},
        ],
        "totals": totals,
    })
}

fn names(q: &Query) -> Vec<Vec<String>> {
    q.totals.iter().map(|l| l.names.clone()).collect()
}

#[test]
fn rollup_is_every_proper_prefix_in_projection_order_ignoring_axis() {
    let q = lower(spec(json!("rollup"))).unwrap();
    assert_eq!(names(&q), vec![vec!["Item Category".to_string(), "Class".into()], vec!["Item Category".into()], Vec::<String>::new()]);
}

#[test]
fn a_level_names_dimensions_by_alias_or_field_in_any_order() {
    let q = lower(spec(json!([[], ["Month(Date)", "Item Category"], ["item class"]]))).unwrap();
    assert_eq!(names(&q), vec![vec![], vec!["Item Category".to_string(), "Month(Date)".into()], vec!["Class".to_string()]]);
    // References are the projections', in projection order.
    assert_eq!(q.totals[1].keep, vec!["p0".to_string(), "p3".into()]);
}

#[test]
fn totals_go_back_out_as_lists() {
    let q = lower(spec(json!("rollup"))).unwrap();
    let back = q.to_spec().to_value();
    assert_eq!(back["totals"], json!([["Item Category", "Class"], ["Item Category"], []]));
    let again = lower(back).unwrap();
    assert_eq!(again.totals, q.totals);
    // None asked, none written.
    let plain = lower(spec(Value::Null)).unwrap();
    assert!(plain.totals.is_empty());
    assert!(plain.to_spec().to_value().get("totals").is_none());
}

#[test]
fn levels_are_refused_where_they_mean_nothing() {
    let err = |totals: Value| lower(spec(totals)).unwrap_err();
    assert!(err(json!([["Store Sales Price"]])).contains("is a measure"), "{}", err(json!([["Store Sales Price"]])));
    assert!(err(json!([["Store State"]])).contains("is not a dimension the query projects"));
    assert!(err(json!([["Item Category", "Class", "Month(Date)"]])).contains("keeps every dimension"));
    assert!(err(json!([[], []])).contains("listed twice"));
    assert!(err(json!([["Class", "Class"]])).contains("names 'Class' twice"));
    assert!(err(json!([])).contains("no levels"));
    assert!(err(json!("grand")).contains("not a totals form"));
    assert!(err(json!(["Item Category"])).contains("each level is a list"));
}

#[test]
fn more_than_eight_levels_are_refused() {
    let dims = ["Item Category", "Item Class", "Item Brand", "Store State", "Store Name", "Date"];
    let mut projections: Vec<Value> = dims.iter().map(|d| json!({"field": d})).collect();
    projections.push(json!({"field": "Store Sales Price"}));
    // Nine distinct levels: the prefixes of length 0..=5, then three singles.
    let mut levels: Vec<Value> = (0..6).map(|n| json!(dims[..n])).collect();
    levels.extend(["Item Class", "Item Brand", "Store State"].iter().map(|d| json!([d])));
    let err = lower(json!({"projections": projections, "totals": levels})).unwrap_err();
    assert!(err.contains("9 levels asked for; a query may have at most 8"), "{err}");
}

#[test]
fn the_same_field_twice_is_named_by_alias() {
    let s = json!({
        "projections": [
            {"field": "Date", "decorators": [{"type": "truncate", "grain": "year"}]},
            {"field": "Date", "decorators": [{"type": "truncate", "grain": "month"}]},
            {"field": "Store Sales Price"},
        ],
        "totals": [["Date"]],
    });
    assert!(lower(s.clone()).unwrap_err().contains("matches more than one projection"));
    let mut s = s;
    s["totals"] = json!([["Year(Date)"]]);
    assert_eq!(lower(s).unwrap().totals[0].keep, vec!["p0".to_string()]);
}

#[test]
fn a_query_without_dimensions_has_no_totals() {
    let err = lower(json!({"projections": [{"field": "Store Sales Price"}], "totals": "rollup"})).unwrap_err();
    assert!(err.contains("projects no dimensions"), "{err}");
}

#[test]
fn a_calculated_dimension_is_a_dimension_and_keeps_what_it_reads() {
    let s = json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Item Class"},
            {"calculation": true, "alias": "Label", "sql": "[Item Category] || '/' || [Item Class]@d", "data_type": "string"},
            {"field": "Store Sales Price"},
        ],
        "totals": [["Label"]],
    });
    let err = lower(s.clone()).unwrap_err();
    assert!(err.contains("keeps Label but drops Item Category, which it reads"), "{err}");
    let mut s = s;
    s["totals"] = json!([["Item Category", "Label"], []]);
    assert_eq!(lower(s).unwrap().totals[0].keep, vec!["p0".to_string(), "p2".into()]);
}

// ------------------------------------------------------------ planning

fn plan(spec: Value) -> Result<zsql_planner::Plan, String> {
    let dialects = Dialects::builtin();
    let query = lower(spec)?;
    zsql_planner::Planner::new(tpcds(), &dialects, None).plan_query(query, None).map_err(|e| e.to_string())
}

fn columns(c: &[zsql_planner::columns::Column]) -> Vec<String> {
    c.iter().map(|c| c.name.clone()).collect()
}

/// Category and Class by Store Sales Price, plus whatever `more` adds.
fn by_category_class(more: Value) -> Value {
    let mut s = json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Item Class"},
            {"field": "Store Sales Price"},
        ],
        "totals": [["Item Category"], []],
    });
    for (k, v) in more.as_object().unwrap() {
        s[k] = v.clone();
    }
    s
}

#[test]
fn each_level_is_a_statement_of_its_own_grouped_by_what_it_keeps() {
    let p = plan(by_category_class(json!({}))).unwrap();
    assert_eq!(p.totals.len(), 2);
    let sub = &p.totals[0];
    assert_eq!(sub.level, vec!["Item Category".to_string()]);
    assert_eq!(columns(&sub.columns), vec!["Item Category", "Store Sales Price"]);
    assert!(sub.sql.contains("i_category") && !sub.sql.contains("i_class"), "{}", sub.sql);
    let grand = &p.totals[1];
    assert_eq!(columns(&grand.columns), vec!["Store Sales Price"]);
    assert!(!grand.sql.contains("GROUP BY"), "{}", grand.sql);
    assert!(sub.absent.is_empty() && sub.dropped_filters.is_empty());
    // The detail is planned as it would be without totals.
    let mut plain = by_category_class(json!({}));
    plain.as_object_mut().unwrap().remove("totals");
    assert_eq!(p.sql, plan(plain).unwrap().sql);
}

#[test]
fn a_level_keeps_dimension_filters_and_drops_measure_filters() {
    let p = plan(by_category_class(json!({"filters": [
        {"field": "Item Category", "predicate": "equals", "value": "Books"},
        {"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"},
    ]})))
    .unwrap();
    assert!(p.sql.contains("HAVING"), "{}", p.sql);
    for level in &p.totals {
        assert!(!level.sql.contains("HAVING") && level.sql.contains("'books'"), "{}", level.sql);
        assert_eq!(level.dropped_filters, vec![json!({"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"})]);
    }
}

#[test]
fn an_or_holding_a_measure_filter_drops_whole() {
    let p = plan(by_category_class(json!({"filters": {"and": [
        {"field": "Item Class", "predicate": "equals", "value": "fiction"},
        {"or": [
            {"field": "Item Category", "predicate": "equals", "value": "Books"},
            {"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"},
        ]},
    ]}})))
    .unwrap();
    let level = &p.totals[1];
    assert!(level.sql.contains("'fiction'") && !level.sql.contains("'books'"), "{}", level.sql);
    assert_eq!(level.dropped_filters.len(), 2, "{:?}", level.dropped_filters);
}

#[test]
fn top_n_restricts_a_level_that_drops_its_dimension() {
    let p = plan(by_category_class(json!({"filters": [
        {"field": "Item Class", "predicate": "top_n", "value": "5", "top_n_measure": "Store Sales Price"},
    ]})))
    .unwrap();
    let grand = &p.totals[1];
    assert!(grand.dropped_filters.is_empty());
    assert!(grand.sql.contains("i_class"), "the ranking is kept: {}", grand.sql);
}

#[test]
fn a_share_keeps_the_details_denominator_or_is_absent() {
    // Auto partition with Category and Class: the denominator is per Category.
    let s = by_category_class(json!({"projections": [
        {"field": "Item Category"},
        {"field": "Item Class"},
        {"field": "Store Sales Price"},
        {"field": "Store Sales Price", "alias": "Share", "decorators": [{"type": "contribute"}]},
    ]}));
    let p = plan(s.clone()).unwrap();
    let (sub, grand) = (&p.totals[0], &p.totals[1]);
    assert!(sub.absent.is_empty(), "{:?}", sub.absent);
    assert_eq!(columns(&sub.columns), vec!["Item Category", "Store Sales Price", "Share"]);
    assert_eq!(grand.absent, vec!["Share".to_string()]);
    assert_eq!(columns(&grand.columns), vec!["Store Sales Price"]);
    // A level left with nothing to compute is refused, saying why.
    let mut only = s;
    only["projections"].as_array_mut().unwrap().remove(2);
    let err = plan(only).unwrap_err();
    assert!(err.contains("the level [] leaves nothing to compute: Share"), "{err}");
}

#[test]
fn a_running_window_needs_its_order_and_partition() {
    let s = json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Date", "decorators": [{"type": "truncate", "grain": "month"}]},
            {"field": "Store Sales Price"},
            {"field": "Store Sales Price", "alias": "Running", "decorators": [{"type": "window", "function": "sum", "mode": "running", "partition_refs": ["-1"]}]},
        ],
        "totals": [["Month(Date)"], ["Item Category"], []],
    });
    let p = plan(s).unwrap();
    assert_eq!(p.totals[0].absent, vec!["Running".to_string()], "partitioned by Category");
    assert_eq!(p.totals[1].absent, vec!["Running".to_string()], "ordered by the date");
    assert_eq!(p.totals[2].absent, vec!["Running".to_string()]);
}

#[test]
fn a_prior_period_is_computed_at_a_grand_total_when_a_date_filter_says_which() {
    let s = |filters: Value| {
        json!({
            "projections": [
                {"field": "Item Category"},
                {"field": "Store Sales Price"},
                {"field": "Store Sales Price", "alias": "LY", "decorators": [{"type": "temporalize", "transform": "year_over_year"}]},
            ],
            "filters": filters,
            "totals": [[]],
        })
    };
    let with = plan(s(json!([{"field": "Date", "predicate": "between", "value": "2001-01-01", "value_end": "2001-12-31"}]))).unwrap();
    assert!(with.totals[0].absent.is_empty(), "{:?}", with.totals[0].absent);
    assert_eq!(columns(&with.totals[0].columns), vec!["Store Sales Price", "LY"]);
}

#[test]
fn a_calculation_needing_a_dropped_dimension_is_absent_and_one_aggregating_it_lifts() {
    let s = by_category_class(json!({"projections": [
        {"field": "Item Category"},
        {"field": "Item Class"},
        {"field": "Store Sales Price"},
        {"calculation": true, "alias": "Per Class", "sql": "sum([Store Sales Price]@m) / count(distinct [Item Class]@d)"},
        {"calculation": true, "alias": "Tagged", "sql": "[Store Sales Price]@m * case when [Item Class]@d = 'x' then 1 else 0 end"},
        {"calculation": true, "alias": "Classes", "sql": "count(distinct [Item Class]@d)"},
    ]}));
    let p = plan(s).unwrap();
    // `Tagged` reads dropped `Item Class` outside an aggregate (PostAgg), so it is absent.
    // `Per Class` aggregates `Item Class` inside `count(distinct ...)` and `Classes` lifts it,
    // so both survive at the grand total level.
    assert_eq!(p.totals[1].absent, vec!["Tagged".to_string()]);
    assert_eq!(columns(&p.totals[1].columns), vec!["Store Sales Price", "Per Class", "Classes"]);
    assert!(p.totals[1].sql.to_lowercase().contains("count(distinct"), "{}", p.totals[1].sql);
}

#[test]
fn measures_from_two_facts_total_through_the_merge() {
    let s = json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Item Class"},
            {"field": "Store Sales Price"},
            {"field": "Catalog Sales Price"},
        ],
        "totals": "rollup",
    });
    let p = plan(s).unwrap();
    assert_eq!(p.totals.len(), 2);
    assert_eq!(columns(&p.totals[1].columns), vec!["Store Sales Price", "Catalog Sales Price"]);
    assert!(p.totals[1].sql.contains("store_sales") && p.totals[1].sql.contains("catalog_sales"), "{}", p.totals[1].sql);
}
