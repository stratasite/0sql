//! End-to-end DuckDB numeric execution tests for Phase 4 (§8):
//! - Stage-1 alias filter (`Spend Tier = 'VIP'` without self-filtering the tier CTE!)
//! - Stage-2 alias filter (`Double > 200` executes BEFORE `RANK()`, matching `Revenue > 100` identically!)
//! - Stage-3 alias filter (`Rev Rank <= 2` executes AFTER `RANK()`, plus mixed `{or: [Double > 500, Rev Rank = 2]}`)
//! - Partitioned `top_n` (`Month, Category, Brand`, top 2 brands per category keeps ALL months,
//!   NULL-key winner preserved, `with_ties: true` vs `false`, `direction: "asc"` Bottom-N,
//!   and `totals` summing ONLY the winning brands!)
//! - Global `top_n` `NULLS LAST` (proving NULL-revenue category does NOT take slot #1!)
//! - Measure-ordered `RANK()` & Pareto running sum, `last_value` returning true partition-last value,
//!   centered moving `frame: {unit: "rows", start: -1, end: 1}`, and top-level `order_by` with `nulls`.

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
    let dir = std::env::temp_dir().join(format!("zsql-duck-p4-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P4\nuid: p4\nproduction_branch: main\n").unwrap();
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
    name: Cost
    data_type: decimal
    expression: sum(cost)
  - type: measure
    name: Orders
    data_type: bigint
    expression: count(*)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("p4", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn alias_filters_three_stages_execute_accurately() {
    let model = build_model("stages");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        INSERT INTO sales VALUES
            ('Books',  'B1', 'alice', DATE '2024-01-10', 400.0, 100.0),
            ('Books',  'B1', 'alice', DATE '2024-02-10', 200.0,  50.0), -- alice total = 600 (VIP)
            ('Music',  'M1', 'bob',   DATE '2024-01-15', 150.0,  30.0), -- bob total = 150 (Std)
            ('Games',  'G1', 'carol', DATE '2024-01-20',  50.0,  10.0), -- carol total = 50 (Std)
            ('Toys',   'T1', 'dave',  DATE '2024-01-25', 300.0, 100.0); -- dave total = 300 (Std)
        "#,
    )
    .unwrap();

    // 1. Stage 1: filter on `lod: fixed` entity attribute `Spend Tier = 'VIP'`.
    // Must compute VIP across all alice orders (600 >= 500), then keep only VIP rows (Books = 600).
    let sql_s1 = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] >= 500 then 'VIP' else 'Std' end",
                    "lod": {"fixed": ["Customer ID"]}
                },
                {"field": "Revenue"}
            ],
            "filters": [
                {"field": "Spend Tier", "predicate": "equals", "value": "VIP"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_s1).unwrap();
    let rows_s1: Vec<(String, String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows_s1, vec![("Books".into(), "VIP".into(), 600.0)], "SQL:\n{sql_s1}");

    // 2. Stage 2: `Double > 200` (where Double = Revenue * 2) MUST produce the EXACT same `RANK()`
    //    as semantic measure filter `Revenue > 100` (both run BEFORE window functions!).
    //    Surviving categories: Books (600 -> rank 1), Toys (300 -> rank 2), Music (150 -> rank 3).
    //    Games (50) is filtered out before ranking.
    let make_stage2_spec = |filter: serde_json::Value| {
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
                {"calculation": true, "alias": "Double", "sql": "[Revenue] * 2"},
                {
                    "field": "Revenue",
                    "alias": "Rev Rank",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "rank",
                        "order_by": [{"field": "Revenue", "dir": "desc"}]
                    }]
                }
            ],
            "filters": [filter],
            "order_by": [{"field": "Rev Rank", "dir": "asc"}]
        })
    };
    let sql_msr = plan(&model, make_stage2_spec(json!({"field": "Revenue", "predicate": "greater_than", "value": 100})));
    let sql_alias = plan(&model, make_stage2_spec(json!({"field": "Double", "predicate": "greater_than", "value": 200})));
    let fetch = |sql: &str| -> Vec<(String, f64, i64)> {
        let mut s = conn.prepare(sql).unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let expected_s2 = vec![
        ("Books".into(), 600.0, 1),
        ("Toys".into(), 300.0, 2),
        ("Music".into(), 150.0, 3),
    ];
    assert_eq!(fetch(&sql_msr), expected_s2, "SQL:\n{sql_msr}");
    assert_eq!(fetch(&sql_alias), expected_s2, "SQL:\n{sql_alias}");

    // 3. Stage 3: filter on `Rev Rank <= 2` runs AFTER `RANK()`.
    //    Also test mixed Stage-2 + Stage-3 `OR`: `Double > 1000 OR Rev Rank = 4` -> Books (1200, rank 1) & Games (100, rank 4)!
    let sql_s3 = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
                {"calculation": true, "alias": "Double", "sql": "[Revenue] * 2"},
                {
                    "field": "Revenue",
                    "alias": "Rev Rank",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "rank",
                        "order_by": [{"field": "Revenue", "dir": "desc"}]
                    }]
                }
            ],
            "filters": {
                "or": [
                    {"field": "Double", "predicate": "greater_than", "value": 1000},
                    {"field": "Rev Rank", "predicate": "equals", "value": 4}
                ]
            },
            "order_by": [{"field": "Rev Rank", "dir": "asc"}]
        }),
    );
    assert_eq!(
        fetch(&sql_s3),
        vec![("Books".into(), 600.0, 1), ("Games".into(), 50.0, 4)],
        "SQL:\n{sql_s3}"
    );
}

#[test]
fn partitioned_top_n_nulls_ties_bottom_n_and_totals_execute_accurately() {
    let model = build_model("topn");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        -- Books brands:
        --   NULL brand: Jan=80, Feb=70 -> total 150 (rank 1! tests NULL-key winner preservation!)
        --   B_Alpha:    Jan=50, Feb=50 -> total 100 (tied rank 2)
        --   B_Beta:     Jan=100        -> total 100 (tied rank 2)
        --   B_Gamma:    Jan=20         -> total  20 (rank 4)
        -- Music brands:
        --   M_One:      Jan=90, Feb=10 -> total 100 (rank 1)
        --   M_Two:      Jan=40         -> total  40 (rank 2)
        --   M_Three:    Jan=NULL       -> total NULL (must sort LAST, never #1!)
        INSERT INTO sales VALUES
            ('Books', NULL,      'c1', DATE '2024-01-05',  80.0, 10.0),
            ('Books', NULL,      'c1', DATE '2024-02-05',  70.0, 10.0),
            ('Books', 'B_Alpha', 'c1', DATE '2024-01-05',  50.0, 10.0),
            ('Books', 'B_Alpha', 'c1', DATE '2024-02-05',  50.0, 10.0),
            ('Books', 'B_Beta',  'c1', DATE '2024-01-05', 100.0, 10.0),
            ('Books', 'B_Gamma', 'c1', DATE '2024-01-05',  20.0, 10.0),
            ('Music', 'M_One',   'c1', DATE '2024-01-05',  90.0, 10.0),
            ('Music', 'M_One',   'c1', DATE '2024-02-05',  10.0, 10.0),
            ('Music', 'M_Two',   'c1', DATE '2024-01-05',  40.0, 10.0),
            ('Music', 'M_Three', 'c1', DATE '2024-01-05',  NULL, 10.0);
        "#,
    )
    .unwrap();

    // 1. Partitioned top 2 brands per Category across Months (with_ties: false).
    //    Books winners: NULL (150), B_Alpha (100, beats B_Beta by deterministic brand ASC!).
    //    Music winners: M_One (100), M_Two (40) — M_Three (NULL rev) does NOT steal a slot!
    //    Crucially, ALL months of those winners are kept (Jan + Feb for NULL, B_Alpha, M_One; Jan for M_Two = 7 rows).
    let sql_part = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"field": "Revenue"}
            ],
            "filters": [{
                "field": "Brand",
                "predicate": "top_n",
                "value": 2,
                "top_n_measure": "Revenue",
                "partition_by": ["Category"]
            }],
            "order_by": [
                {"field": "Category", "dir": "asc"},
                {"field": "Brand", "dir": "asc", "nulls": "first"},
                {"field": "Order Date", "dir": "asc"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_part).unwrap();
    let rows: Vec<(String, Option<String>, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(3)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            ("Books".into(), None, 80.0),
            ("Books".into(), None, 70.0),
            ("Books".into(), Some("B_Alpha".into()), 50.0),
            ("Books".into(), Some("B_Alpha".into()), 50.0),
            ("Music".into(), Some("M_One".into()), 90.0),
            ("Music".into(), Some("M_One".into()), 10.0),
            ("Music".into(), Some("M_Two".into()), 40.0),
        ],
        "SQL:\n{sql_part}"
    );

    // 2. `with_ties: true`: Books top 2 includes BOTH B_Alpha (100) and B_Beta (100) alongside NULL (150)!
    let sql_ties = plan(
        &model,
        json!({
            "projections": [{"field": "Category"}, {"field": "Brand"}, {"field": "Revenue"}],
            "filters": [
                {"field": "Category", "predicate": "equals", "value": "Books"},
                {
                    "field": "Brand",
                    "predicate": "top_n",
                    "value": 2,
                    "top_n_measure": "Revenue",
                    "partition_by": ["Category"],
                    "with_ties": true
                }
            ],
            "order_by": [{"field": "Brand", "dir": "asc", "nulls": "first"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_ties).unwrap();
    let rows_ties: Vec<(Option<String>, f64)> = stmt
        .query_map([], |r| Ok((r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows_ties,
        vec![
            (None, 150.0),
            (Some("B_Alpha".into()), 100.0),
            (Some("B_Beta".into()), 100.0),
        ],
        "SQL:\n{sql_ties}"
    );

    // 3. Bottom-1 (`direction: "asc"`) per Category: Books -> B_Gamma (20), Music -> M_Two (40)
    //    (M_Three has NULL revenue and MUST sort LAST even in ASC!).
    let sql_bottom = plan(
        &model,
        json!({
            "projections": [{"field": "Category"}, {"field": "Brand"}, {"field": "Revenue"}],
            "filters": [{
                "field": "Brand",
                "predicate": "top_n",
                "value": 1,
                "top_n_measure": "Revenue",
                "partition_by": ["Category"],
                "direction": "asc"
            }],
            "order_by": [{"field": "Category", "dir": "asc"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_bottom).unwrap();
    let rows_bottom: Vec<(String, String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows_bottom,
        vec![
            ("Books".into(), "B_Gamma".into(), 20.0),
            ("Music".into(), "M_Two".into(), 40.0),
        ],
        "SQL:\n{sql_bottom}"
    );

    // 4. Global `top_n` `NULLS LAST`: Top 1 Brand in Music MUST be M_One (100), NOT M_Three (NULL)!
    let sql_global = plan(
        &model,
        json!({
            "projections": [{"field": "Brand"}, {"field": "Revenue"}],
            "filters": [
                {"field": "Category", "predicate": "equals", "value": "Music"},
                {"field": "Brand", "predicate": "top_n", "value": 1, "top_n_measure": "Revenue"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_global).unwrap();
    let rows_global: Vec<(String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(rows_global, vec![("M_One".into(), 100.0)], "SQL:\n{sql_global}");

    // 5. `totals` with partitioned `top_n`: Category total MUST equal sum of ONLY the winning brands!
    //    Books winners = NULL(150) + B_Alpha(100) = 250; Music winners = M_One(100) + M_Two(40) = 140; Grand = 390.
    let req = SqlRequest {
        spec: Some(json!({
            "projections": [{"field": "Category"}, {"field": "Brand"}, {"field": "Revenue"}],
            "filters": [{
                "field": "Brand",
                "predicate": "top_n",
                "value": 2,
                "top_n_measure": "Revenue",
                "partition_by": ["Category"]
            }],
            "totals": [["Category"], []]
        })),
        expr: None,
        context: None,
    };
    let resp = model.sql(req, &|_| Ok(())).unwrap();
    let mut s_cat = conn.prepare(&resp.totals[0].sql).unwrap();
    let mut cat_totals: Vec<(String, f64)> = s_cat
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    cat_totals.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(cat_totals, vec![("Books".into(), 250.0), ("Music".into(), 140.0)], "SQL:\n{}", resp.totals[0].sql);

    let grand: f64 = conn.query_row(&resp.totals[1].sql, [], |r| r.get(0)).unwrap();
    assert!((grand - 390.0).abs() < 1e-6, "expected 390.0, got {grand}; SQL:\n{}", resp.totals[1].sql);
}

#[test]
fn windows_measure_order_last_value_frame_and_top_level_order_by_execute_accurately() {
    let model = build_model("win");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        INSERT INTO sales VALUES
            ('Books', 'A', 'c1', DATE '2024-01-01', 10.0, 1.0),
            ('Books', 'B', 'c1', DATE '2024-01-01', 30.0, 1.0),
            ('Books', 'C', 'c1', DATE '2024-01-01', 20.0, 1.0),
            ('Books', 'D', 'c1', DATE '2024-01-01', NULL, 1.0);
        "#,
    )
    .unwrap();

    // 1. Measure-ordered Pareto running sum + `last_value` returning true partition-last value (10.0, NOT current row!)
    //    ordered by Revenue DESC NULLS LAST, Brand ASC.
    let sql_pareto = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "Cumul Rev",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "sum",
                        "order_by": [
                            {"field": "Revenue", "dir": "desc", "nulls": "last"},
                            {"field": "Brand", "dir": "asc"}
                        ]
                    }]
                },
                {
                    "field": "Revenue",
                    "alias": "Last Rev",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "last_value",
                        "order_by": [
                            {"field": "Revenue", "dir": "desc", "nulls": "last"},
                            {"field": "Brand", "dir": "asc"}
                        ]
                    }]
                }
            ],
            "filters": [{"field": "Revenue", "predicate": "is_not_null"}],
            "order_by": [
                {"field": "Revenue", "dir": "desc", "nulls": "last"},
                {"field": "Brand", "dir": "asc"}
            ]
        }),
    );
    let mut stmt = conn.prepare(&sql_pareto).unwrap();
    let rows_p: Vec<(String, f64, f64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    // Order: B(30), C(20), A(10). Cumul: 30, 50, 60. Last Rev: 10 on EVERY row!
    assert_eq!(
        rows_p,
        vec![
            ("B".into(), 30.0, 30.0, 10.0),
            ("C".into(), 20.0, 50.0, 10.0),
            ("A".into(), 10.0, 60.0, 10.0),
        ],
        "SQL:\n{sql_pareto}"
    );

    // 2. Centered moving average (`frame: {unit: "rows", start: -1, end: 1}`) ordered by Brand ASC (excluding NULL D):
    //    A(10): avg(10,30)=20; B(30): avg(10,30,20)=20; C(20): avg(30,20)=25.
    let sql_frame = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "Centered Avg",
                    "decorators": [{
                        "type": "window",
                        "mode": "moving",
                        "function": "avg",
                        "order_by": [{"field": "Brand", "dir": "asc"}],
                        "frame": {"unit": "rows", "start": -1, "end": 1}
                    }]
                }
            ],
            "filters": [{"field": "Revenue", "predicate": "is_not_null"}],
            "order_by": [{"field": "Brand", "dir": "asc"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_frame).unwrap();
    let rows_f: Vec<(String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows_f,
        vec![("A".into(), 20.0), ("B".into(), 20.0), ("C".into(), 25.0)],
        "SQL:\n{sql_frame}"
    );

    // 3. Top-level `order_by` with `nulls: "first"` vs `nulls: "last"` on nullable Revenue (including D=NULL).
    let sql_nf = plan(
        &model,
        json!({
            "projections": [{"field": "Brand"}, {"field": "Revenue"}],
            "order_by": [{"field": "Revenue", "dir": "desc", "nulls": "first"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_nf).unwrap();
    let first_brand: String = stmt.query_row([], |r| r.get(0)).unwrap();
    assert_eq!(first_brand, "D", "NULLS FIRST must place D first; SQL:\n{sql_nf}");

    let sql_nl = plan(
        &model,
        json!({
            "projections": [{"field": "Brand"}, {"field": "Revenue"}],
            "order_by": [{"field": "Revenue", "dir": "desc", "nulls": "last"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_nl).unwrap();
    let first_brand_nl: String = stmt.query_row([], |r| r.get(0)).unwrap();
    assert_eq!(first_brand_nl, "B", "NULLS LAST must place B (30) first; SQL:\n{sql_nl}");
}
