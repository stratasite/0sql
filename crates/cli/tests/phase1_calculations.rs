//! End-to-end DuckDB numeric execution tests for Phase 1 calculations:
//! - Row-grain pushdown (`avg`, `max`, conditional `sum` over `count(*)`)
//! - Linear `sum` distribution with NULL terms and single-table additive constant
//! - Rule 4b vs Rule 4c (Alice $60 + $60 = $120 per-customer vs per-line-item)
//! - Rule 4c pure-dim `AND` conjunct pushed into inner `WHERE`
//! - Inlined single-universe `PostAgg` over decorated `month(Date)`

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
    let dir = std::env::temp_dir().join(format!("zsql-duck-p1-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P1\nuid: p1\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: Region
    data_type: string
    expression: region
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: dimension
    name: Customer ID
    data_type: string
    expression: customer_id
  - type: dimension
    name: Order Date
    data_type: date
    expression: order_date
  - type: measure
    name: Gross
    data_type: decimal
    expression: sum(gross)
  - type: measure
    name: Discount
    data_type: decimal
    expression: sum(discount)
  - type: measure
    name: Orders
    data_type: bigint
    expression: count(*)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("p1", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn row_pushdown_avg_max_and_conditional_count_star_return_exact_numbers() {
    let model = build_model("row");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Region", "order_by": "asc"},
                {"field": "Gross"},
                {"calculation": true, "alias": "Avg Gross", "sql": "avg([Gross])"},
                {"calculation": true, "alias": "Max Gross", "sql": "max([Gross])"},
                {"calculation": true, "alias": "Book Orders", "data_type": "bigint",
                 "sql": "sum(case when [Category] = 'Books' then [Orders] end)"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (region VARCHAR, category VARCHAR, customer_id VARCHAR, order_date DATE, gross DOUBLE, discount DOUBLE);
        INSERT INTO sales VALUES
            ('East', 'Books', 'c1', DATE '2024-01-10', 10.0, 2.0),
            ('East', 'Books', 'c2', DATE '2024-01-11', 30.0, NULL),
            ('East', 'Music', 'c3', DATE '2024-01-12', 50.0, 5.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let row: (String, f64, f64, f64, i64) = stmt
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap();
    assert_eq!(row, ("East".to_string(), 90.0, 30.0, 50.0, 2), "SQL:\n{sql}");
}

#[test]
fn linear_sum_handles_null_terms_and_single_table_constants_accurately() {
    let model = build_model("lin");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Region", "order_by": "asc"},
                {"calculation": true, "alias": "Net", "sql": "sum([Gross] - [Discount])"},
                {"calculation": true, "alias": "Shifted", "sql": "sum(2 * [Gross] + 1)"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (region VARCHAR, category VARCHAR, customer_id VARCHAR, order_date DATE, gross DOUBLE, discount DOUBLE);
        INSERT INTO sales VALUES
            ('East', 'Books', 'c1', DATE '2024-01-10', 100.0, NULL),
            ('West', 'Books', 'c2', DATE '2024-01-11', NULL, NULL);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(String, Option<f64>, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    // East: Gross=100, Discount=NULL -> Net=100 (NOT NULL!), Shifted = 2*100 + 1*1 = 201
    // West: Gross=NULL, Discount=NULL -> Net=NULL (all terms NULL), Shifted = 2*0 + 1*1 = 1 (1 row!)
    assert_eq!(
        rows,
        vec![
            ("East".to_string(), Some(100.0), Some(201.0)),
            ("West".to_string(), None, Some(1.0)),
        ],
        "SQL:\n{sql}"
    );
}

#[test]
fn pure_structure_4b_vs_4c_with_alice_two_60_dollar_orders_and_where_pushdown() {
    let model = build_model("4bc");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Region", "order_by": "asc"},
                {"field": "Gross"},
                // 4b: measure in predicate, no entity dim in target -> row grain (counts line items > 100)
                {"calculation": true, "alias": "Big Lines", "data_type": "bigint",
                 "sql": "count(case when [Gross] > 100 then 1 end)"},
                // 4c: measure in predicate WITH entity dim Customer ID -> auto include: [Customer ID]
                {"calculation": true, "alias": "Big Spenders", "data_type": "bigint",
                 "sql": "count(distinct case when [Gross] > 100 then [Customer ID] end)"},
                // 4c with pure-dim AND conjunct pushed into inner WHERE
                {"calculation": true, "alias": "Big Book Spenders", "data_type": "bigint",
                 "sql": "count(distinct case when [Category] = 'Books' and [Gross] > 100 then [Customer ID] end)"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (region VARCHAR, category VARCHAR, customer_id VARCHAR, order_date DATE, gross DOUBLE, discount DOUBLE);
        -- Alice spends $60 (Books) + $60 (Books) = $120 total (> 100, but 0 lines > 100)
        -- Bob spends $80 (Books) + $80 (Music) = $160 total (> 100 overall, but only $80 in Books!)
        -- Carol spends $150 (Music) = $150 total (1 line > 100, 0 in Books)
        INSERT INTO sales VALUES
            ('East', 'Books', 'alice', DATE '2024-01-10', 60.0, 0.0),
            ('East', 'Books', 'alice', DATE '2024-01-11', 60.0, 0.0),
            ('East', 'Books', 'bob',   DATE '2024-01-12', 80.0, 0.0),
            ('East', 'Music', 'bob',   DATE '2024-01-13', 80.0, 0.0),
            ('East', 'Music', 'carol', DATE '2024-01-14', 150.0, 0.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let row: (String, f64, i64, i64, i64) = stmt
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap();
    // Gross = 430, Big Lines = 1 (Carol), Big Spenders = 3 (Alice, Bob, Carol), Big Book Spenders = 1 (Alice only!)
    assert_eq!(row, ("East".to_string(), 430.0, 1, 3, 1), "SQL:\n{sql}");
}

#[test]
fn inlined_postagg_over_decorated_month_executes_cleanly_on_duckdb() {
    let model = build_model("postagg-date");
    let sql = plan(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}], "order_by": "asc"},
                {"calculation": true, "alias": "H2 Gross", "sql": "case when [Order Date] >= DATE '2024-06-01' then [Gross] else 0 end"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (region VARCHAR, category VARCHAR, customer_id VARCHAR, order_date DATE, gross DOUBLE, discount DOUBLE);
        INSERT INTO sales VALUES
            ('East', 'Books', 'c1', DATE '2024-05-15', 50.0, 0.0),
            ('East', 'Books', 'c2', DATE '2024-06-20', 120.0, 0.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<f64> = stmt
        .query_map([], |r| r.get::<_, f64>(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows, vec![0.0, 120.0], "SQL:\n{sql}");
}
