//! End-to-end DuckDB numeric execution regression tests for all Critical/High
//! code review fixes:
//! - Date-projected `temporalize` (Month(Order Date) + Revenue + YoY %) — verifies non-NULL exact YoY %!
//! - `temporalize(percent_change: false)` on `lod: include` AND `temporalize` on Rule 4c `auto_include`
//! - Calc-ranked `top_n` (`Margin`) WITH underlying `Revenue` & `Cost` also projected
//! - `lod: fixed` entity dim (`Spend Tier`) + `contribute` (`% of Total`) AND `contribute` on `lod: include`
//! - Stage-1 alias filter (`Spend Tier = 'VIP'`) + `temporalize` (filters BOTH 2024 and 2023!)
//! - Stage-2 mixed `OR` with unprojected semantic measure + Stage-3 transitive calc over window + Stage-2 date filter
//! - `totals` with `lod: exclude [Brand], query_filters: ignore_excluded` + `Brand = 'B1'`
//! - `lod: include` with `query_filters: ignore` as sole measure + `State = 'CA'`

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
    let dir = std::env::temp_dir().join(format!("zsql-duck-rh-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: RH\nuid: rh\nproduction_branch: main\n").unwrap();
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
    name: Cost
    data_type: decimal
    expression: sum(cost)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("rh", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn date_projected_temporalize_and_lod_temporalize_execute_accurately() {
    let model = build_model("temp");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        INSERT INTO sales VALUES
            -- 2023-06: alice=100, bob=100 (total 200, avg cust = 100, >100 custs = 0)
            ('CA', 'Books', 'B1', 'alice', DATE '2023-06-10', 100.0, 40.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2023-06-15', 100.0, 40.0),
            -- 2024-06: alice=200, bob=100 (total 300 -> +50% YoY!, avg cust = 150, >100 custs = 1)
            ('CA', 'Books', 'B1', 'alice', DATE '2024-06-10', 200.0, 50.0),
            ('CA', 'Books', 'B1', 'bob',   DATE '2024-06-15', 100.0, 40.0),
            -- 2023-07: carol=150 (1 cust >100)
            ('CA', 'Books', 'B1', 'carol', DATE '2023-07-05', 150.0, 50.0),
            -- 2024-07: carol=150, dave=200 (2 custs >100 -> +100% YoY!)
            ('CA', 'Books', 'B1', 'carol', DATE '2024-07-05', 150.0, 50.0),
            ('CA', 'Books', 'B1', 'dave',  DATE '2024-07-10', 200.0, 50.0);
        "#,
    )
    .unwrap();

    // 1. Date-projected `temporalize` (Month(Order Date) + Revenue + YoY %) — previously 100% NULL!
    let sql_yoy = plan(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "YoY",
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-06-01", "value_end": "2024-06-30"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_yoy).unwrap();
    let rows: Vec<(f64, Option<f64>)> = stmt.query_map([], |r| Ok((r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(rows.len(), 1, "SQL:\n{sql_yoy}");
    assert!((rows[0].0 - 300.0).abs() < 1e-6, "SQL:\n{sql_yoy}");
    assert!((rows[0].1.expect("YoY must not be NULL!") - 0.5).abs() < 1e-6, "expected +0.5 YoY, got {:?}; SQL:\n{sql_yoy}", rows[0].1);

    // 2. `temporalize(percent_change: false)` on `lod: include` as sole measure (previously orphaned `orig_inner` as root!).
    //    2023-06 avg customer spend = 100.0 (2024-06 is 150.0).
    let sql_ly = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "LY Avg Cust",
                    "sql": "avg([Revenue])",
                    "lod": {"include": ["Customer ID"]},
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": false}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-06-01", "value_end": "2024-06-30"}]
        }),
    );
    let (st, ly_val): (String, f64) = conn.query_row(&sql_ly, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(st, "CA");
    assert!((ly_val - 100.0).abs() < 1e-6, "expected 100.0 LY avg cust, got {ly_val}; SQL:\n{sql_ly}");

    // 3. `temporalize` on Rule 4c `auto_include` without projected date (previously 0.0 due to CTE hash collision!).
    //    2023-07 has 1 customer > 100 (carol); 2024-07 has 2 customers > 100 (carol, dave) -> +1.0 (100% YoY)!
    let sql_4c = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Big Cust YoY",
                    "sql": "count(distinct case when [Revenue] > 100 then [Customer ID] end)",
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-07-01", "value_end": "2024-07-31"}]
        }),
    );
    let (_, yoy_4c): (String, f64) = conn.query_row(&sql_4c, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!((yoy_4c - 1.0).abs() < 1e-6, "expected +1.0 YoY on Rule 4c, got {yoy_4c}; SQL:\n{sql_4c}");
}

#[test]
fn top_n_calc_contribute_lod_stage_filters_and_totals_execute_accurately() {
    let model = build_model("combo");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        INSERT INTO sales VALUES
            -- CA Books: B1 rev=100 cost=10 (margin 0.90), B2 rev=200 cost=180 (margin 0.10), B3 rev=50 cost=25 (margin 0.50)
            ('CA', 'Books', 'B1', 'alice', DATE '2024-01-10', 100.0,  10.0),
            ('CA', 'Books', 'B2', 'bob',   DATE '2024-01-10', 200.0, 180.0),
            ('CA', 'Books', 'B3', 'carol', DATE '2024-02-10',  50.0,  25.0),
            -- NY Books: B4 rev=400 cost=100 (margin 0.75)
            ('NY', 'Books', 'B4', 'alice', DATE '2024-01-10', 400.0, 100.0),
            -- 2023 for alice (VIP total = 500 across 2024, or 1000 lifetime) vs bob (200 Std)
            ('CA', 'Books', 'B1', 'alice', DATE '2023-01-10', 250.0,  25.0),
            ('CA', 'Books', 'B2', 'bob',   DATE '2023-01-10', 200.0, 180.0);
        "#,
    )
    .unwrap();

    // 1. Calc-ranked `top_n` (`Margin`) WITH `Revenue` and `Cost` ALSO projected!
    //    Top 2 CA brands by Margin: B1 (0.90) and B3 (0.50) — NOT B2 (0.10)!
    let sql_topn = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {"field": "Cost"},
                {"calculation": true, "alias": "Margin", "sql": "([Revenue] - [Cost]) / nullif([Revenue], 0)"}
            ],
            "filters": [
                {"field": "State", "predicate": "equals", "value": "CA"},
                {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"},
                {"field": "Brand", "predicate": "top_n", "value": 2, "top_n_measure": "Margin", "partition_by": ["Category"]}
            ],
            "order_by": [{"field": "Margin", "dir": "desc"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_topn).unwrap();
    let brands: Vec<String> = stmt.query_map([], |r| r.get(1)).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(brands, vec!["B1".to_string(), "B3".to_string()], "SQL:\n{sql_topn}");

    // 2. `lod: fixed` entity dim (`Spend Tier`) + `contribute` (`% of Total`) — previously returned all NULL!
    let sql_contrib_ent = plan(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] >= 500 then 'VIP' else 'Std' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
                },
                {"field": "State"},
                {
                    "field": "Revenue",
                    "alias": "Share in Tier",
                    "decorators": [{"type": "contribute", "partition_refs": ["Spend Tier"]}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}],
            "order_by": [{"field": "Spend Tier", "dir": "desc"}, {"field": "State", "dir": "asc"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_contrib_ent).unwrap();
    let shares: Vec<(String, String, f64)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
    // VIP = alice (CA=100, NY=400 -> shares 0.2 and 0.8); Std = bob(200)+carol(50) all CA -> share 1.0.
    assert_eq!(shares.len(), 3, "SQL:\n{sql_contrib_ent}");
    assert!((shares[0].2 - 0.2).abs() < 1e-6 && (shares[1].2 - 0.8).abs() < 1e-6, "shares={shares:?}\nSQL:\n{sql_contrib_ent}");

    // 3. `contribute` on `lod: include` (share of total across states) sums to 1.0!
    let sql_contrib_inc = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Avg Cust Share",
                    "sql": "avg([Revenue])",
                    "lod": {"include": ["Customer ID"]},
                    "decorators": [{"type": "contribute"}]
                }
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_contrib_inc).unwrap();
    let inc_shares: Vec<f64> = stmt.query_map([], |r| r.get(1)).unwrap().map(|r| r.unwrap()).collect();
    let total_share: f64 = inc_shares.iter().sum();
    assert!((total_share - 1.0).abs() < 1e-6, "inc_shares={inc_shares:?}\nSQL:\n{sql_contrib_inc}");

    // 4. Stage-1 alias filter (`Spend Tier = 'VIP'`) + `temporalize`: BOTH 2024 (CA alice=100) AND 2023 (CA alice=250) filtered to VIP!
    //    YoY = (100 - 250) / 250 = -0.60 (NOT (100 - 450) / 450!).
    let sql_s1_temp = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] >= 500 then 'VIP' else 'Std' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
                },
                {
                    "field": "Revenue",
                    "alias": "YoY",
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]
                }
            ],
            "filters": [
                {"field": "State", "predicate": "equals", "value": "CA"},
                {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"},
                {"field": "Spend Tier", "predicate": "equals", "value": "VIP"}
            ]
        }),
    );
    let (_, _, vip_yoy): (String, String, f64) = conn.query_row(&sql_s1_temp, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert!((vip_yoy - (-0.6)).abs() < 1e-6, "expected -0.60 VIP YoY, got {vip_yoy}; SQL:\n{sql_s1_temp}");

    // 5. Stage-2 mixed OR with unprojected measure (`Revenue > 150`) + Stage-3 transitive calc over window (`RankPlus1 <= 3`).
    let sql_s23 = plan(
        &model,
        json!({
            "projections": [
                {"field": "Brand"},
                {"field": "Cost"},
                {
                    "field": "Cost",
                    "alias": "Cost Rank",
                    "decorators": [{"type": "window", "mode": "running", "function": "rank", "order_by": [{"field": "Cost", "dir": "desc"}]}]
                },
                {"calculation": true, "alias": "RankPlus1", "sql": "[Cost Rank] + 1"}
            ],
            "filters": {
                "and": [
                    {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"},
                    {
                        "or": [
                            {"field": "Brand", "predicate": "equals", "value": "B3"},
                            {"field": "Revenue", "predicate": "greater_than", "value": 150}
                        ]
                    },
                    {"field": "RankPlus1", "predicate": "less_than_or_equal_to", "value": 3}
                ]
            },
            "order_by": [{"field": "Cost Rank", "dir": "asc"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_s23).unwrap();
    let s23_brands: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    // Surviving Stage-2 OR: B2 (rev 200, cost 180 -> rank 1), B4 (rev 400, cost 100 -> rank 2), B3 (cost 25 -> rank 3).
    // Stage-3 RankPlus1 <= 3 keeps rank 1 & rank 2 -> B2, B4!
    assert_eq!(s23_brands, vec!["B2".to_string(), "B4".to_string()], "SQL:\n{sql_s23}");

    // 6. `totals` with `lod: exclude [Brand], query_filters: ignore_excluded` + `Brand = 'B1'`:
    //    Category total at level `["Category"]` MUST keep `ignore_excluded` -> 750.0 (all 2024 brands), NOT 100.0 (B1 only)!
    let req_tot = SqlRequest {
        spec: Some(json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "All Brands Cat Rev",
                    "lod": {"exclude": ["Brand"], "query_filters": "ignore_excluded"}
                }
            ],
            "filters": [
                {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"},
                {"field": "Brand", "predicate": "equals", "value": "B1"}
            ],
            "totals": [["Category"]]
        })),
        expr: None,
        context: None,
    };
    let resp_tot = model.sql(req_tot, &|_| Ok(())).unwrap();
    let (_, b1_rev, all_brands_rev): (String, f64, f64) =
        conn.query_row(&resp_tot.totals[0].sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert!((b1_rev - 100.0).abs() < 1e-6, "SQL:\n{}", resp_tot.totals[0].sql);
    assert!((all_brands_rev - 750.0).abs() < 1e-6, "expected 750.0 (all brands), got {all_brands_rev}; SQL:\n{}", resp_tot.totals[0].sql);

    // 7. `lod: include` with `query_filters: ignore` as sole measure + `State = 'CA'`: MUST return ONLY CA!
    let sql_inc_ign = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {"calculation": true, "alias": "Avg Cust AllTime", "sql": "avg([Revenue])", "lod": {"include": ["Customer ID"], "query_filters": "ignore"}}
            ],
            "filters": [{"field": "State", "predicate": "equals", "value": "CA"}]
        }),
    );
    let mut stmt = conn.prepare(&sql_inc_ign).unwrap();
    let states: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(states, vec!["CA".to_string()], "SQL:\n{sql_inc_ign}");
}

#[test]
fn shifted_lod_preserves_top_n_and_snapshot_strategies() {
    // 1. `top_n` + `lod: include` + `temporalize`: shifted 2023 LOD CTE MUST retain the `top_n` strategy!
    let model = build_model("shifted_strat");
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE sales (state VARCHAR, category VARCHAR, brand VARCHAR, customer_id VARCHAR, order_date DATE, revenue DOUBLE, cost DOUBLE);
        INSERT INTO sales VALUES
            -- 2024: B1 is the top 1 brand (rev 500 vs B2 rev 100)
            ('CA', 'Books', 'B1', 'alice', DATE '2024-06-01', 500.0, 100.0),
            ('CA', 'Books', 'B2', 'bob',   DATE '2024-06-01', 100.0,  20.0),
            -- 2023: B1 alice = 200; B2 bob = 1000 (excluded by top_n 1 Brand!)
            ('CA', 'Books', 'B1', 'alice', DATE '2023-06-01', 200.0,  40.0),
            ('CA', 'Books', 'B2', 'bob',   DATE '2023-06-01', 1000.0, 200.0);
        "#,
    )
    .unwrap();
    let sql_topn_lod = plan(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "LY Top Brand Avg Cust",
                    "sql": "avg([Revenue])",
                    "lod": {"include": ["Customer ID"]},
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": false}]
                }
            ],
            "filters": [
                {"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"},
                {"field": "Brand", "predicate": "top_n", "value": 1, "top_n_measure": "Revenue"}
            ]
        }),
    );
    // If `top_n` were dropped on the shifted 2023 CTE, avg(200, 1000) would be 600.0 instead of 200.0!
    let (_, ly_top): (String, f64) = conn.query_row(&sql_topn_lod, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!((ly_top - 200.0).abs() < 1e-6, "expected 200.0 (top_n B1 only), got {ly_top}; SQL:\n{sql_topn_lod}");

    // 2. Snapshot measure + `lod: include` + `temporalize`: shifted 2023 LOD CTE MUST shift the as-of snapshot strategy!
    let dir = std::env::temp_dir().join(format!("zsql-duck-rh-snap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: Snap\nuid: snap\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.balances.yml"),
        r#"name: Balances
physical_name: balances
datasource: duck
cost: 100
snapshot: Snapshot Date
fields:
  - type: dimension
    name: State
    data_type: string
    expression: state
  - type: dimension
    name: Customer ID
    data_type: string
    expression: customer_id
  - type: dimension
    name: Snapshot Date
    data_type: date
    expression: snapshot_date
  - type: measure
    name: Balance
    data_type: decimal
    snapshot: ending
    expression: sum(balance)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let snap_model = Model::from_loaded("snap", "main", loaded, dialects()).unwrap();

    let sconn = Connection::open_in_memory().unwrap();
    sconn
        .execute_batch(
            r#"
        CREATE TABLE balances (state VARCHAR, customer_id VARCHAR, snapshot_date DATE, balance DOUBLE);
        INSERT INTO balances VALUES
            -- 2023 has TWO snapshots: Jan=100, Dec=200 (ending snapshot as-of Dec 2023 = 200, NOT sum 300!)
            ('CA', 'alice', DATE '2023-01-31', 100.0),
            ('CA', 'alice', DATE '2023-12-31', 200.0),
            -- 2024 has TWO snapshots: Jan=300, Dec=400 (ending snapshot as-of Dec 2024 = 400)
            ('CA', 'alice', DATE '2024-01-31', 300.0),
            ('CA', 'alice', DATE '2024-12-31', 400.0);
        "#,
        )
        .unwrap();
    let sql_snap_lod = plan(
        &snap_model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "LY Ending Avg Bal",
                    "sql": "avg([Balance])",
                    "lod": {"include": ["Customer ID"]},
                    "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": false}]
                }
            ],
            "filters": [
                {"field": "Snapshot Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}
            ]
        }),
    );
    // If snapshot strategy were dropped on 2023, alice would sum 100+200 = 300.0 instead of 200.0!
    let (_, ly_bal): (String, f64) = sconn.query_row(&sql_snap_lod, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!((ly_bal - 200.0).abs() < 1e-6, "expected 200.0 (2023-12-31 ending snapshot), got {ly_bal}; SQL:\n{sql_snap_lod}");
}
