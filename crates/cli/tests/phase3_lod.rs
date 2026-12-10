//! End-to-end DuckDB numeric execution tests for Phase 3 Explicit LOD (§7):
//! - `lod: "row"` histogram (`Order Size`) & `lod: "row"` overriding Rule 4c
//! - `lod: include` (single/multi-agg, `avg([AOV])`, `temporalize` over `lod: include`)
//! - `lod: exclude` (`Share of Category`, `ignore_excluded`, grand total `CROSS JOIN`)
//! - `lod: fixed` Sub-mode 1 (`Spend Tier` with NULL customer_id reconciling totals, `temporalize` apply vs ignore)
//! - `lod: fixed` Sub-mode 2 (`fixed: ["State"]`, `fixed: []` with `query_filters: "ignore"`)
//! - `lod: fixed` Sub-mode 3 (3-CTE participating-entity lifetime spend average per State)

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
    let dir = std::env::temp_dir().join(format!("zsql-duck-p3-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P3\nuid: p3\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: State
    data_type: string
    expression: state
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
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("p3", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn lod_row_histogram_and_rule4c_override_execute_accurately() {
    let model = build_model("row");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        -- Alice has two $60 orders ($120 total -> >100 per customer, 0 single lines >100)
        -- Bob has one $150 order ($150 total -> >100 per customer AND 1 single line >100)
        INSERT INTO sales VALUES
            ('CA', 'Books', 'B1', 'alice', DATE '2024-01-10', 60.0),
            ('CA', 'Books', 'B1', 'alice', DATE '2024-01-11', 60.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2024-01-12', 150.0);
        "#,
    )
    .unwrap();

    // 1. Row-level histogram: Small = 2 orders ($120), Big = 1 order ($150).
    let sql_hist = plan(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Order Size",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 100 then 'Big' else 'Small' end",
                    "lod": "row",
                    "order_by": "asc"
                },
                {"field": "Orders"},
                {"field": "Revenue"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_hist).unwrap();
    let rows: Vec<(String, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows, vec![("Big".into(), 1, 150.0), ("Small".into(), 2, 120.0)], "SQL:\n{sql_hist}");

    // 2. Compare default Rule 4c (2 customers: alice + bob) vs explicit `lod: "row"` (1 customer: bob only).
    let sql_cmp = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Per Customer",
                    "data_type": "bigint",
                    "sql": "count(distinct case when [Revenue] > 100 then [Customer ID] end)"
                },
                {
                    "calculation": true,
                    "alias": "Per Line Item",
                    "data_type": "bigint",
                    "sql": "count(distinct case when [Revenue] > 100 then [Customer ID] end)",
                    "lod": "row"
                }
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_cmp).unwrap();
    let row: (String, i64, i64) = stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!(row, ("CA".into(), 2, 1), "SQL:\n{sql_cmp}");
}

#[test]
fn lod_include_multi_agg_postagg_alias_and_temporalize_execute_accurately() {
    let model = build_model("include");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        -- 2024: alice = 60+40 = 100 (2 orders, AOV 50); bob = 200 (1 order, AOV 200) -> avg cust rev = 150, max = 200, avg cust AOV = 125
        -- 2023: alice = 100 -> avg cust rev = 100 -> YoY = (150 - 100) / 100 = +0.50
        INSERT INTO sales VALUES
            ('CA', 'Books', 'B1', 'alice', DATE '2024-05-01', 60.0),
            ('CA', 'Books', 'B1', 'alice', DATE '2024-05-02', 40.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2024-05-03', 200.0),
            ('CA', 'Books', 'B1', 'alice', DATE '2023-05-01', 100.0);
        "#,
    )
    .unwrap();

    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {"calculation": true, "alias": "AOV", "sql": "[Revenue] / nullif([Orders], 0)"},
                {
                    "calculation": true,
                    "alias": "Avg Cust Rev",
                    "sql": "avg([Revenue])",
                    "lod": {"include": ["Customer ID"]}
                },
                {
                    "calculation": true,
                    "alias": "Avg to Max",
                    "sql": "avg([Revenue]) / nullif(max([Revenue]), 0)",
                    "lod": {"include": ["Customer ID"]}
                },
                {
                    "calculation": true,
                    "alias": "Avg Cust AOV",
                    "sql": "avg([AOV])",
                    "lod": {"include": ["Customer ID"]}
                },
                {
                    "calculation": true,
                    "alias": "Avg Cust YoY",
                    "sql": "avg([Revenue])",
                    "lod": {"include": ["Customer ID"]},
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    let (st, aov, avg_c, ratio, avg_aov, yoy): (String, f64, f64, f64, f64, f64) =
        stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).unwrap();
    assert_eq!(st, "CA");
    assert!((aov - 100.0).abs() < 1e-6, "overall AOV=300/3=100, got {aov}");
    assert!((avg_c - 150.0).abs() < 1e-6, "avg cust rev=150, got {avg_c}");
    assert!((ratio - 0.75).abs() < 1e-6, "150/200=0.75, got {ratio}");
    assert!((avg_aov - 125.0).abs() < 1e-6, "avg(50, 200)=125, got {avg_aov}");
    assert!((yoy - 0.5).abs() < 1e-6, "(150-100)/100=0.5, got {yoy}, SQL:\n{sql}");
}

#[test]
fn lod_exclude_and_fixed_coarse_execute_accurately() {
    let model = build_model("exclude-fixed-coarse");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        INSERT INTO sales VALUES
            ('CA', 'Books', 'Acme', 'c1', DATE '2024-01-10', 30.0),
            ('CA', 'Books', 'Beta', 'c2', DATE '2024-01-11', 70.0),
            ('NY', 'Books', 'Acme', 'c3', DATE '2024-01-12', 100.0);
        "#,
    )
    .unwrap();

    // Query filters: State = CA AND Brand = Acme.
    // - Revenue = 30
    // - Category Total (exclude Brand, ignore_excluded) = 30 + 70 = 100 (CA only, all brands!)
    // - All Sales (fixed: [], query_filters: "ignore") = 30 + 70 + 100 = 200 (all states, all brands!)
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "CA Category Total",
                    "lod": {"exclude": ["Brand"], "query_filters": "ignore_excluded"}
                },
                {
                    "field": "Revenue",
                    "alias": "Global Total",
                    "lod": {"fixed": [], "query_filters": "ignore"}
                },
                {"calculation": true, "alias": "Share of CA Cat", "sql": "[Revenue] / nullif([CA Category Total], 0)"}
            ],
            "filters": [
                {"field": "State", "predicate": "equals", "value": "CA"},
                {"field": "Brand", "predicate": "equals", "value": "Acme"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    let (cat, brand, rev, ca_cat, global, share): (String, String, f64, f64, f64, f64) =
        stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).unwrap();
    assert_eq!((cat, brand), ("Books".into(), "Acme".into()));
    assert_eq!((rev, ca_cat, global), (30.0, 100.0, 200.0), "SQL:\n{sql}");
    assert!((share - 0.30).abs() < 1e-6, "got {share}, SQL:\n{sql}");
}

#[test]
fn lod_fixed_entity_dimension_reconciles_null_keys_and_temporal_cohorts() {
    let model = build_model("fixed-entity");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        -- alice: 2024 = 600 (VIP), 2023 = 100 (Standard in 2023 alone; 700 VIP lifetime!)
        -- bob:   2024 = 200 (Standard), 2023 = 200 (Standard)
        -- NULL customer_id: 2024 = 50 (unmatched -> NULL Spend Tier, NOT dropped & NO fan-out!)
        INSERT INTO sales VALUES
            ('CA', 'Books', 'B1', 'alice', DATE '2024-06-01', 600.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2024-06-02', 200.0),
            ('CA', 'Books', 'B1', NULL,    DATE '2024-06-03', 50.0),
            ('CA', 'Books', 'B1', 'alice', DATE '2023-06-01', 100.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2023-06-02', 200.0);
        "#,
    )
    .unwrap();

    // 1. 2024 breakdown by Spend Tier (query_filters: apply) -> NULL(50), Standard(200), VIP(600); sum = 850 (exact!).
    let sql_tier = plan(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 500 then 'VIP' else 'Standard' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "apply"},
                    "order_by": "asc"
                },
                {"field": "Revenue"}
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_tier).unwrap();
    let rows: Vec<(Option<String>, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![(Some("Standard".into()), 200.0), (Some("VIP".into()), 600.0), (None, 50.0)],
        "SQL:\n{sql_tier}"
    );

    // 2. Lifetime cohort (`query_filters: "ignore"`) + YoY:
    //    alice is VIP in BOTH 2024 (600) and 2023 (100) -> VIP YoY = (600 - 100)/100 = +5.0!
    //    bob is Standard in BOTH 2024 (200) and 2023 (200) -> Standard YoY = 0.0!
    let sql_lifetime = plan(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 500 then 'VIP' else 'Standard' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"},
                    "order_by": "asc"
                },
                {"field": "Revenue", "alias": "Rev"},
                {
                    "field": "Revenue",
                    "alias": "Rev YoY",
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_lifetime).unwrap();
    let rows: Vec<(Option<String>, f64, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            (Some("Standard".into()), 200.0, Some(0.0)),
            (Some("VIP".into()), 600.0, Some(5.0)),
            (None, 50.0, None),
        ],
        "SQL:\n{sql_lifetime}"
    );
}

#[test]
fn lod_fixed_rollup_computes_true_participating_entity_averages_per_state() {
    let model = build_model("fixed-rollup");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE);
        -- alice shops in CA ($60) AND NY ($40) -> lifetime total = $100
        -- bob shops ONLY in CA ($200) -> lifetime total = $200
        -- carol shops ONLY in NY ($300) -> lifetime total = $300
        -- Participating entities:
        --   CA: {alice ($100), bob ($200)} -> avg lifetime spend = 150.0 (NOT (60+200)/2 = 130!)
        --   NY: {alice ($100), carol ($300)} -> avg lifetime spend = 200.0 (NOT (40+300)/2 = 170!)
        INSERT INTO sales VALUES
            ('CA', 'Books', 'B1', 'alice', DATE '2024-01-10', 60.0),
            ('NY', 'Books', 'B1', 'alice', DATE '2024-01-11', 40.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2024-01-12', 200.0),
            ('NY', 'Books', 'B1', 'carol', DATE '2024-01-13', 300.0);
        "#,
    )
    .unwrap();

    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "State", "order_by": "asc"},
                {"field": "Revenue"},
                {
                    "calculation": true,
                    "alias": "Avg Customer Lifetime Spend",
                    "sql": "avg([Revenue])",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
                }
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(String, f64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![("CA".into(), 260.0, 150.0), ("NY".into(), 340.0, 200.0)],
        "SQL:\n{sql}"
    );
}
