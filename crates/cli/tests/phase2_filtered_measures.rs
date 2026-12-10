//! End-to-end DuckDB numeric execution tests for Phase 2 projection-scoped filtered measures:
//! - Side-by-side filtered measures, NULL for non-matching groups (not 0), NULL dimension keys
//! - `override_filters: true` replacing matching query filter while keeping non-overridden filters
//! - Query-level `HAVING` alongside full-joined filtered fork (dropped groups stay dropped)
//! - Filtered `contribute`, filtered `temporalize`, filtered calculations
//! - `avg([US Revenue])`, compound `avg([US Revenue]) / avg([EU Revenue])`, `sum([US] + [EU])`
//! - Rule 4a slice fork (`sum(case when [Category] = 'Books' then [Distinct Customers] end)`)

use duckdb::Connection;
use serde_json::json;
use std::sync::OnceLock;
use zsql_core::{Model, SqlRequest};
use zsql_dialect::Dialects;

fn dialects() -> &'static Dialects {
    static D: OnceLock<Dialects> = OnceLock::new();
    D.get_or_init(Dialects::builtin)
}

fn build_model(name: &str) -> Model {
    let dir = std::env::temp_dir().join(format!("zsql-duck-p2-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P2\nuid: p2\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: Country
    data_type: string
    expression: country
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: dimension
    name: Brand
    data_type: string
    expression: brand
  - type: dimension
    name: Customer ID
    data_type: string
    expression: customer_id
  - type: dimension
    name: Order Date
    data_type: date
    expression: order_date
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
  - type: measure
    name: Orders
    data_type: bigint
    expression: count(*)
  - type: measure
    name: Distinct Customers
    data_type: bigint
    expression: count(distinct customer_id)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("p2", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn side_by_side_filtered_measures_preserve_nulls_and_null_keys() {
    let model = build_model("side-by-side");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category", "order_by": "asc"},
                {"field": "Revenue", "alias": "Total Revenue"},
                {
                    "field": "Revenue",
                    "alias": "US Revenue",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                },
                {
                    "field": "Orders",
                    "alias": "US Orders",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                },
                {"calculation": true, "alias": "US Share", "sql": "[US Revenue] / nullif([Total Revenue], 0)"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'B1', 'c1', DATE '2024-01-10', 100.0),
            ('EU', 'Books', 'B1', 'c2', DATE '2024-01-11', 300.0),
            ('EU', 'Music', 'B2', 'c3', DATE '2024-01-12', 50.0),
            ('US', NULL,    'B3', 'c4', DATE '2024-01-13', 20.0),
            ('EU', NULL,    'B3', 'c5', DATE '2024-01-14', 80.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(Option<String>, Option<f64>, Option<f64>, Option<i64>, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    // Books: Total=400, US=100, US Orders=1, US Share=0.25
    // Music: Total=50, US=NULL, US Orders=NULL (NOT 0!), US Share=NULL
    // NULL:  Total=100, US=20, US Orders=1, US Share=0.20 (single merged NULL row!)
    assert_eq!(
        rows,
        vec![
            (Some("Books".into()), Some(400.0), Some(100.0), Some(1), Some(0.25)),
            (Some("Music".into()), Some(50.0), None, None, None),
            (None, Some(100.0), Some(20.0), Some(1), Some(0.20)),
        ],
        "SQL:\n{sql}"
    );
}

#[test]
fn override_filters_replaces_country_and_keeps_date_filter() {
    let model = build_model("override");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category", "order_by": "asc"},
                {"field": "Revenue", "alias": "US Revenue"},
                {
                    "field": "Revenue",
                    "alias": "EU Revenue",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "EU"}],
                    "override_filters": true
                }
            ],
            "filters": [
                {"field": "Country", "predicate": "equals", "value": "US"},
                {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'B1', 'c1', DATE '2024-03-01', 100.0),
            ('EU', 'Books', 'B1', 'c2', DATE '2024-04-01', 250.0),
            ('EU', 'Books', 'B1', 'c3', DATE '2023-04-01', 999.0),
            ('EU', 'Music', 'B2', 'c4', DATE '2024-05-01', 75.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(String, Option<f64>, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    // 2023 EU row (999) MUST be excluded; Music returns NULL for US and 75 for EU.
    assert_eq!(
        rows,
        vec![
            ("Books".into(), Some(100.0), Some(250.0)),
            ("Music".into(), None, Some(75.0)),
        ],
        "SQL:\n{sql}"
    );
}

#[test]
fn query_level_having_does_not_reintroduce_dropped_groups_from_filtered_fork() {
    let model = build_model("having");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category", "order_by": "asc"},
                {"field": "Revenue", "alias": "Total Revenue"},
                {
                    "field": "Revenue",
                    "alias": "US Revenue",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                }
            ],
            "filters": [
                {"field": "Revenue", "predicate": "greater_than", "value": "100"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'B1', 'c1', DATE '2024-01-10', 200.0),
            ('US', 'Music', 'B2', 'c2', DATE '2024-01-11', 40.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(String, f64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    // Music (Total=40 <= 100) MUST NOT sneak back in through the US Revenue FULL JOIN!
    assert_eq!(rows, vec![("Books".into(), 200.0, 200.0)], "SQL:\n{sql}");
}

#[test]
fn filtered_aliases_aggregates_and_rule4a_slice_fork_return_exact_numbers() {
    let model = build_model("alias-agg-4a");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand", "order_by": "asc"},
                {"field": "Revenue", "alias": "US Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
                {"field": "Revenue", "alias": "EU Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "EU"}]},
                {"calculation": true, "alias": "Avg US", "sql": "avg([US Revenue])"},
                {"calculation": true, "alias": "Avg Ratio", "sql": "avg([US Revenue]) / nullif(avg([EU Revenue]), 0)"},
                {"calculation": true, "alias": "Combined", "sql": "sum([US Revenue] + [EU Revenue])"},
                {
                    "calculation": true,
                    "alias": "Book Customers",
                    "data_type": "bigint",
                    "sql": "sum(case when [Category] = 'Books' then [Distinct Customers] end)"
                }
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'Acme', 'c1', DATE '2024-01-10', 10.0),
            ('US', 'Books', 'Acme', 'c1', DATE '2024-01-11', 30.0),
            ('US', 'Music', 'Acme', 'c2', DATE '2024-01-12', 50.0),
            ('EU', 'Books', 'Acme', 'c3', DATE '2024-01-13', 15.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let row: (String, f64, f64, f64, f64, f64, i64) = stmt
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .unwrap();
    // Acme:
    // US Revenue = 10+30+50 = 90, EU Revenue = 15
    // Avg US = (10+30+50)/3 = 30, Avg EU = 15 -> Avg Ratio = 2.0
    // Combined = 90 + 15 = 105
    // Book Customers = count(distinct customer_id) where category='Books' = 2 (c1, c3; c2 is Music!)
    assert_eq!(row, ("Acme".into(), 90.0, 15.0, 30.0, 2.0, 105.0, 2), "SQL:\n{sql}");
}

#[test]
fn filtered_contribute_and_filtered_temporalize_execute_accurately() {
    let model = build_model("contrib-temp");

    // 1. Filtered contribute: US Brand Share ignores query filter `Brand = Acme` in denominator,
    //    while keeping `Country = US` in both numerator and denominator.
    let sql_c = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand"},
                {
                    "field": "Revenue",
                    "alias": "US Brand Share",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}],
                    "decorators": [{"type": "contribute", "ignore_partition_filters": true}]
                }
            ],
            "filters": [{"field": "Brand", "predicate": "equals", "value": "Acme"}]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'Acme', 'c1', DATE '2024-06-01', 60.0),
            ('US', 'Books', 'Beta', 'c2', DATE '2024-06-02', 40.0),
            ('EU', 'Books', 'Acme', 'c3', DATE '2024-06-03', 500.0),
            ('US', 'Books', 'Acme', 'c4', DATE '2023-06-01', 30.0);
        "#,
    )
    .unwrap();

    // All US revenue across all years/brands = 60 + 40 + 30 = 130; Acme US = 60 + 30 = 90 -> 90/130
    let mut stmt = conn.prepare(&sql_c).unwrap();
    let (brand, share): (String, f64) = stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(brand, "Acme");
    assert!((share - (90.0 / 130.0)).abs() < 1e-6, "got {share}, SQL:\n{sql_c}");

    // 2. Filtered temporalize: US 2024 YoY alongside unfiltered Revenue!
    let sql_t = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand", "order_by": "asc"},
                {"field": "Revenue", "alias": "All Revenue"},
                {
                    "field": "Revenue",
                    "alias": "US 2024 YoY",
                    "filters": [
                        {"field": "Country", "predicate": "equals", "value": "US"},
                        {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}
                    ],
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [{"field": "Brand", "predicate": "equals", "value": "Acme"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_t).unwrap();
    let (brand, all_rev, yoy): (String, f64, f64) = stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    // Acme All Revenue = 60 + 500 + 30 = 590.
    // Acme US 2024 = 60, Acme US 2023 = 30 -> YoY = (60 - 30) / 30 = +1.0 (100%)!
    assert_eq!(brand, "Acme");
    assert_eq!(all_rev, 590.0, "SQL:\n{sql_t}");
    assert!((yoy - 1.0).abs() < 1e-6, "expected YoY=1.0, got {yoy}, SQL:\n{sql_t}");
}

#[test]
fn shorthand_where_and_where_bang_execute_end_to_end_on_duckdb() {
    let model = build_model("shorthand");
    let expr = r#"
        Category asc,
        Revenue as "US Rev",
        Revenue where! (Country = 'EU') as "EU Rev",
        Revenue where (Brand = 'B1') as "US B1 Rev"
        where Country = 'US'
    "#;
    let req = SqlRequest { spec: None, expr: Some(expr.to_string()), context: None };
    let sql = model.sql(req, &|_| Ok(())).unwrap().sql;

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (country VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('US', 'Books', 'B1', 'c1', DATE '2024-01-10', 100.0),
            ('US', 'Books', 'B2', 'c2', DATE '2024-01-11', 50.0),
            ('EU', 'Books', 'B1', 'c3', DATE '2024-01-12', 200.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let row: (String, f64, f64, f64) = stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
    // US Rev = 150, EU Rev = 200 (overrides Country=US!), US B1 Rev = 100 (intersects Country=US AND Brand=B1!)
    assert_eq!(row, ("Books".into(), 150.0, 200.0, 100.0), "SQL:\n{sql}");
}
