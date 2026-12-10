//! Phase 4 Alias Filtering, Partitioned/Bottom/Tie-Aware `top_n`,
//! Measure-Ordered Windows, `last_value` Frame Fix, Explicit `frame`,
//! and Top-Level `order_by` tests (§8):
//! - Exact-name/synonym ambiguity rule & `field_type: "alias"` disambiguation (no false fuzzy ambiguity)
//! - Deterministic 3-stage filter placement: Stage 1 (Dimension calc / `lod: fixed` dim),
//!   Stage 2 (PostAgg calc / temporalize / contribute / mixed Stage-1+2 OR),
//!   Stage 3 (Window alias / mixed Stage-2+3 OR)
//! - Stage validation refusals (`top_n` in OR, Stage-2/3 OR with unprojected dim,
//!   Stage-2/3 OR with date filter under `temporalize`)
//! - Partitioned `top_n` (exact grain `partition_by ∪ {field}`), Bottom-N (`direction: "asc"`),
//!   `with_ties: true` (`RANK()`), deterministic `<field> ASC` tiebreak, calc-ranked `top_n_measure`,
//!   refusal of filtered/window/lod `top_n_measure`, `totals` survival
//! - Measure-ordered windows (array `order_by` + `nulls`), `last_value` full-partition frame fix,
//!   explicit `frame`, top-level `order_by` with `nulls`, `totals` dropping Stage-2/3 filters & pruning `order_by`
//! - `to_spec()` round-trip for alias filters, extended `top_n`, and top-level `order_by`

use serde_json::json;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_planner::Plan;
use zsql_semantic::SemanticModel;

fn dialects() -> &'static Dialects {
    static D: OnceLock<Dialects> = OnceLock::new();
    D.get_or_init(Dialects::builtin)
}

fn build_mini_model(name: &str) -> SemanticModel {
    let dir = std::env::temp_dir().join(format!("zsql-p4-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P4\nuid: p4\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "pg:\n  name: PG\n  adapter: postgres\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: pg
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
    synonyms: [Sales Total]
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
    SemanticModel::build(loaded.snapshot).unwrap()
}

fn plan_mini(model: &SemanticModel, spec: serde_json::Value) -> Result<Plan, String> {
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects().base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, model, &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(model, dialects(), None)
        .plan_query_explained(q, None, true)
        .map_err(|e| e.to_string())
}

#[test]
fn alias_filter_ambiguity_and_disambiguation() {
    let model = build_mini_model("ambig");

    // 1. Exact collision with a model field name (`Revenue`) MUST refuse and ask for `field_type: "alias"`.
    let err_name = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Revenue", "sql": "[Revenue] * 1.1"}
            ],
            "filters": [
                {"field": "Revenue", "predicate": "greater_than", "value": 100}
            ]
        }),
    )
    .unwrap_err();
    assert!(
        err_name.contains("matches both") && err_name.contains("alias"),
        "expected ambiguity error mentioning alias, got: {err_name}"
    );

    // 2. Exact collision with a model field synonym (`Sales Total`) MUST also refuse.
    let err_syn = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Sales Total", "sql": "[Revenue] * 1.1"}
            ],
            "filters": [
                {"field": "Sales Total", "predicate": "greater_than", "value": 100}
            ]
        }),
    )
    .unwrap_err();
    assert!(
        err_syn.contains("matches both") && err_syn.contains("alias"),
        "expected synonym ambiguity error, got: {err_syn}"
    );

    // 3. Disambiguating with `field_type: "alias"` succeeds and filters the computed alias!
    let p_alias = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Revenue", "sql": "[Revenue] * 1.1"}
            ],
            "filters": [
                {"field": "Revenue", "field_type": "alias", "predicate": "greater_than", "value": 100}
            ]
        }),
    )
    .unwrap();
    assert!(p_alias.sql.contains("1.1") && p_alias.sql.contains("> 100"), "SQL:\n{}", p_alias.sql);

    // 4. Near-miss fuzzy name (`Revenu` or `Net Revenue`) must NOT falsely collide with `Revenue`.
    let p_near = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Net Revenue", "sql": "[Revenue] - [Cost]"}
            ],
            "filters": [
                {"field": "Net Revenue", "predicate": "greater_than", "value": 50}
            ]
        }),
    )
    .unwrap();
    assert!(p_near.sql.contains("> 50"), "SQL:\n{}", p_near.sql);
}

#[test]
fn alias_filter_three_stages_and_refusals() {
    let model = build_mini_model("stages");

    // 1. Stage 1: Dimension calc filter (`Order Size = 'Big'`) runs pre-agg in WHERE on the fact scan.
    let p1 = plan_mini(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Order Size",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 100 then 'Big' else 'Small' end",
                    "lod": "row"
                },
                {"field": "Orders"}
            ],
            "filters": [
                {"field": "Order Size", "predicate": "equals", "value": "Big"}
            ]
        }),
    )
    .unwrap();
    assert!(p1.sql.contains("WHERE"), "Stage-1 WHERE expected:\n{}", p1.sql);
    assert!(!p1.sql.contains("WITH"), "Stage-1 stays single-pass:\n{}", p1.sql);

    // 2. Stage 2: PostAgg calc filter (`Margin > 0.2`) runs on root Merge WHERE (before window functions).
    let p2 = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
                {"calculation": true, "alias": "Margin", "sql": "([Revenue] - [Cost]) / [Revenue]"},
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
            "filters": [
                {"field": "Margin", "predicate": "greater_than", "value": 0.2}
            ]
        }),
    )
    .unwrap();
    // Root Merge has BOTH `rank() OVER (...)` in SELECT and Margin filter in WHERE (no extra Stage-3 CTE).
    assert!(p2.sql.contains("WHERE") && p2.sql.contains("rank() OVER"), "SQL:\n{}", p2.sql);
    assert!(!p2.sql.contains("\"Rev Rank\" <="), "no Stage-3 wrapper:\n{}", p2.sql);

    // 3. Stage 3: Window alias filter (`Rev Rank <= 3`) wraps root as CTE and filters in outer WHERE.
    let p3 = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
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
            "filters": [
                {"field": "Rev Rank", "predicate": "less_than_or_equal_to", "value": 3}
            ]
        }),
    )
    .unwrap();
    assert!(p3.sql.contains("rank() OVER"), "window in inner CTE:\n{}", p3.sql);
    assert!(p3.sql.contains("\"Rev Rank\" <= 3"), "outer Stage-3 WHERE:\n{}", p3.sql);

    // 4. Refusal: `top_n` inside an `OR` tree.
    let err_topn_or = plan_mini(
        &model,
        json!({
            "projections": [{"field": "Category"}, {"field": "Revenue"}],
            "filters": {
                "or": [
                    {"field": "Category", "predicate": "top_n", "value": 3, "top_n_measure": "Revenue"},
                    {"field": "Category", "predicate": "equals", "value": "Books"}
                ]
            }
        }),
    )
    .unwrap_err();
    assert!(err_topn_or.contains("top_n") && err_topn_or.contains("OR"), "got: {err_topn_or}");

    // 5. Refusal: Stage-2/3 `OR` mixing an unprojected dimension.
    let err_unproj = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Double", "sql": "[Revenue] * 2"}
            ],
            "filters": {
                "or": [
                    {"field": "State", "predicate": "equals", "value": "CA"},
                    {"field": "Double", "predicate": "greater_than", "value": 100}
                ]
            }
        }),
    )
    .unwrap_err();
    assert!(err_unproj.contains("projected") || err_unproj.contains("OR"), "got: {err_unproj}");

    // 6. Refusal: Stage-2/3 `OR` mixing a date filter when `temporalize` is present.
    let err_temp_date = plan_mini(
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
            "filters": {
                "or": [
                    {"field": "Order Date", "predicate": "greater_than_or_equal_to", "value": "2024-01-01"},
                    {"field": "YoY", "predicate": "greater_than", "value": 0.1}
                ]
            }
        }),
    )
    .unwrap_err();
    assert!(err_temp_date.contains("temporalize") || err_temp_date.contains("date"), "got: {err_temp_date}");
}

#[test]
fn extended_top_n_partitioned_bottom_ties_calc_and_refusals() {
    let model = build_mini_model("topn");

    // 1. Partitioned top_n: top 2 Brands per Category, while projecting Month + Category + Brand.
    // Ranks at exact grain (Category, Brand) via ROW_NUMBER() + deterministic Brand ASC tiebreak.
    let p_part = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"}
            ],
            "filters": [
                {
                    "field": "Brand",
                    "predicate": "top_n",
                    "value": 2,
                    "top_n_measure": "Revenue",
                    "partition_by": ["Category"]
                }
            ]
        }),
    )
    .unwrap();
    assert!(p_part.sql.contains("ROW_NUMBER() OVER (PARTITION BY"), "SQL:\n{}", p_part.sql);
    assert!(p_part.sql.contains("DESC NULLS LAST"), "NULLS LAST in rank:\n{}", p_part.sql);
    assert!(p_part.sql.contains("WHERE __ranked.__rn <= 2"), "rank cutoff:\n{}", p_part.sql);

    // 2. Bottom-N (`direction: "asc"`) + `with_ties: true` uses `RANK()` and `ASC NULLS LAST`, no tiebreak.
    let p_ties = plan_mini(
        &model,
        json!({
            "projections": [{"field": "Category"}, {"field": "Brand"}, {"field": "Revenue"}],
            "filters": [
                {
                    "field": "Brand",
                    "predicate": "top_n",
                    "value": 2,
                    "top_n_measure": "Revenue",
                    "partition_by": ["Category"],
                    "direction": "asc",
                    "with_ties": true
                }
            ]
        }),
    )
    .unwrap();
    assert!(p_ties.sql.contains("RANK() OVER (PARTITION BY"), "SQL:\n{}", p_ties.sql);
    assert!(p_ties.sql.contains("ASC NULLS LAST"), "SQL:\n{}", p_ties.sql);

    // 3. Calc-ranked `top_n_measure`: PostAgg `Margin` (`([Revenue] - [Cost]) / [Revenue]`).
    let p_calc = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"calculation": true, "alias": "Margin", "sql": "([Revenue] - [Cost]) / [Revenue]"}
            ],
            "filters": [
                {
                    "field": "Brand",
                    "predicate": "top_n",
                    "value": 3,
                    "top_n_measure": "Margin",
                    "partition_by": ["Category"]
                }
            ]
        }),
    )
    .unwrap();
    assert!(p_calc.sql.contains("ROW_NUMBER() OVER"), "SQL:\n{}", p_calc.sql);

    // 4. Refusal: ranking by a filtered / window / lod projection alias.
    let err_win = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "RunSum",
                    "decorators": [{"type": "window", "mode": "running", "function": "sum", "order_by": [{"field": "Brand", "dir": "asc"}]}]
                }
            ],
            "filters": [
                {"field": "Brand", "predicate": "top_n", "value": 2, "top_n_measure": "RunSum"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err_win.contains("top_n_measure") || err_win.contains("cannot rank"), "got: {err_win}");
}

#[test]
fn windows_last_value_frame_order_by_totals_and_round_trip() {
    let model = build_mini_model("win");

    // 1. `last_value` emits full-partition frame (`UNBOUNDED FOLLOWING`), and explicit `frame` works,
    //    plus top-level `order_by` with `nulls: "last"`.
    let spec_json = json!({
        "projections": [
            {"field": "Category"},
            {"field": "Brand"},
            {"field": "Revenue"},
            {
                "field": "Revenue",
                "alias": "Last Rev",
                "decorators": [{
                    "type": "window",
                    "mode": "running",
                    "function": "last_value",
                    "partition_refs": ["Category"],
                    "order_by": [{"field": "Revenue", "dir": "desc", "nulls": "last"}]
                }]
            },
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
        "order_by": [
            {"field": "Revenue", "dir": "desc", "nulls": "last"},
            {"field": "Brand", "dir": "asc"}
        ]
    });
    let p = plan_mini(&model, spec_json.clone()).unwrap();
    assert!(
        p.sql.contains("ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING"),
        "last_value full-partition frame expected:\n{}",
        p.sql
    );
    assert!(
        p.sql.contains("ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"),
        "explicit centered frame expected:\n{}",
        p.sql
    );
    assert!(p.sql.contains("desc NULLS LAST"), "top-level order_by nulls last:\n{}", p.sql);

    // 2. `totals` with Stage-2/3 alias filter drops them into `dropped_filters`, keeps partitioned `top_n`,
    //    and prunes dropped-column `order_by`.
    let spec_tot = zsql_spec::Spec::from_value(json!({
        "projections": [
            {"field": "Category"},
            {"field": "Brand"},
            {"field": "Revenue"},
            {"calculation": true, "alias": "Double", "sql": "[Revenue] * 2"}
        ],
        "filters": [
            {"field": "Brand", "predicate": "top_n", "value": 2, "top_n_measure": "Revenue", "partition_by": ["Category"]},
            {"field": "Double", "predicate": "greater_than", "value": 100}
        ],
        "order_by": [
            {"field": "Brand", "dir": "asc"},
            {"field": "Revenue", "dir": "desc"}
        ],
        "totals": [["Category"], []]
    }))
    .unwrap();
    let base = dialects().base().unwrap();
    let q_tot = zsql_spec::lower(&spec_tot, &model, &base).unwrap();
    let plan_tot = zsql_planner::Planner::new(&model, dialects(), None)
        .plan_query_explained(q_tot, None, true)
        .unwrap();
    assert_eq!(plan_tot.totals.len(), 2);
    for t in &plan_tot.totals {
        assert!(
            t.dropped_filters.iter().any(|d| d.to_string().contains("Double")),
            "Double filter dropped at total level: {:?}",
            t.dropped_filters
        );
        assert!(
            t.sql.contains("ROW_NUMBER() OVER"),
            "partitioned top_n survives at total level:\n{}",
            t.sql
        );
    }

    // 3. `to_spec()` round-trip preserves alias filter `field_type: "alias"`, extended `top_n`, and top-level `order_by`.
    let rt_spec = zsql_spec::Spec::from_value(json!({
        "projections": [
            {"field": "Category"},
            {"field": "Brand"},
            {"calculation": true, "alias": "Revenue", "sql": "[Revenue] * 1.1"}
        ],
        "filters": [
            {
                "field": "Brand",
                "predicate": "top_n",
                "value": 2,
                "top_n_measure": "Revenue@m",
                "partition_by": ["Category"],
                "direction": "asc",
                "with_ties": true
            },
            {"field": "Revenue", "field_type": "alias", "predicate": "greater_than", "value": 50}
        ],
        "order_by": [
            {"field": "Revenue", "dir": "desc", "nulls": "last"}
        ]
    }))
    .unwrap();
    let q1 = zsql_spec::lower(&rt_spec, &model, &base).unwrap();
    let round_tripped = q1.to_spec();
    let q2 = zsql_spec::lower(&round_tripped, &model, &base).unwrap();
    let sql1 = zsql_planner::Planner::new(&model, dialects(), None).plan_query(q1, None).unwrap().sql;
    let sql2 = zsql_planner::Planner::new(&model, dialects(), None).plan_query(q2, None).unwrap().sql;
    assert_eq!(sql1, sql2, "round-trip SQL must match!\nSQL1:\n{sql1}\nSQL2:\n{sql2}");
}
