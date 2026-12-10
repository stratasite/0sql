//! Phase 3 Explicit Level-of-Detail (`ProjectionSpec.lod`) tests (§7):
//! - `lod: "row"` (non-aggregating row dimension in GROUP BY + overriding Rule 4c)
//! - `lod: include` (single/multi-agg, PostAgg alias `avg([AOV])`, decorated dim, cross-fact, `temporalize`)
//! - `lod: exclude` (plain measure, PostAgg calc, `ignore_excluded`, `CROSS JOIN`, `totals` simplification)
//! - `lod: fixed` Sub-mode 1 (1:1 entity attribute `LEFT JOIN` + `WHERE IS NOT NULL` + `temporalize` apply vs ignore)
//! - `lod: fixed` Sub-mode 2 (`dims ⊆ query_dims` & `fixed: []`) and Sub-mode 3 (`dims ⊄ query_dims` 3-CTE rollup)
//! - Spec validation guards & `to_spec()` round-trip

use serde_json::json;
use std::path::PathBuf;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_planner::Plan;
use zsql_semantic::SemanticModel;

fn semantic() -> &'static SemanticModel {
    static MODEL: OnceLock<SemanticModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
        let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
        SemanticModel::build(loaded.snapshot).unwrap()
    })
}

fn plan_tpcds(spec: serde_json::Value) -> Result<Plan, String> {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, semantic(), &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(semantic(), &dialects, None)
        .plan_query_explained(q, None, true)
        .map_err(|e| e.to_string())
}

fn build_mini_model(name: &str) -> SemanticModel {
    let dir = std::env::temp_dir().join(format!("zsql-p3-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P3\nuid: p3\nproduction_branch: main\n").unwrap();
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
    data_type: decimal
    expression: sum(revenue)
  - type: measure
    name: Orders
    data_type: bigint
    expression: count(*)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    SemanticModel::build(loaded.snapshot).unwrap()
}

fn plan_mini(model: &SemanticModel, spec: serde_json::Value) -> Result<Plan, String> {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, model, &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(model, &dialects, None)
        .plan_query_explained(q, None, true)
        .map_err(|e| e.to_string())
}

#[test]
fn lod_row_dimension_and_rule4c_override() {
    let model = build_mini_model("row");

    // 1. Non-aggregating `lod: "row"` becomes a GROUP BY dimension.
    let p = plan_mini(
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
            ]
        }),
    )
    .unwrap();
    assert!(!p.sql.contains("WITH"), "single-pass SQL:\n{}", p.sql);
    assert!(p.sql.contains("GROUP BY"), "enters GROUP BY:\n{}", p.sql);
    assert!(p.sql.contains("T0.\"revenue\" > 100"), "unwrapped row expression:\n{}", p.sql);
    assert_eq!(p.columns[0].kind, "dimension");

    // 2. Aggregating `lod: "row"` overrides Rule 4c auto-include to single-pass row grain.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Big Line Buyers",
                    "data_type": "bigint",
                    "sql": "count(distinct case when [Revenue] > 100 then [Customer ID] end)",
                    "lod": "row"
                }
            ]
        }),
    )
    .unwrap();
    assert!(!p.sql.contains("WITH"), "single-pass row grain:\n{}", p.sql);
    assert!(p.sql.contains("count(distinct case when T0.\"revenue\" > 100 then T0.\"customer_id\" end)"), "{}", p.sql);
}

#[test]
fn lod_include_multi_agg_postagg_alias_decorated_dim_cross_fact_and_temporalize() {
    let model = build_mini_model("include");

    // 1. Multiple aggregates in one `lod: include` formula + `PostAgg` alias (`avg([AOV])`) + decorated dim.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {"calculation": true, "alias": "AOV", "sql": "[Revenue] / nullif([Orders], 0)"},
                {
                    "calculation": true,
                    "alias": "Avg to Max Cust",
                    "sql": "avg([Revenue]) / nullif(max([Revenue]), 0)",
                    "lod": {"include": ["Customer ID"]}
                },
                {
                    "calculation": true,
                    "alias": "Avg Daily AOV",
                    "sql": "avg([AOV])",
                    "lod": {"include": [{"field": "Order Date", "decorators": [{"type": "truncate", "grain": "day"}]}]}
                }
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("avg(") && p.sql.contains("max("), "SQL:\n{}", p.sql);
    assert!(p.sql.contains("DATE_TRUNC('day'"), "decorated include dim:\n{}", p.sql);

    // 2. Cross-fact `lod: include` on TPC-DS!
    let p = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {
                "calculation": true,
                "alias": "Avg Omnichannel Cust Spend",
                "sql": "avg(coalesce([Store Net Paid], 0) + coalesce([Catalog Net Paid], 0))",
                "lod": {"include": ["Customer ID"]}
            }
        ]
    }))
    .unwrap();
    assert!(p.sql.contains("store_sales") && p.sql.contains("catalog_sales"), "cross-fact inner merge:\n{}", p.sql);

    // 3. `temporalize` over `lod: include`.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "State"},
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
    )
    .unwrap();
    assert!(p.sql.contains("2024-01-01") && p.sql.contains("2023-01-01"), "shifted lod include:\n{}", p.sql);
}

#[test]
fn lod_exclude_ignore_excluded_cross_join_and_totals_simplification() {
    let model = build_mini_model("exclude");

    // 1. `exclude: ["Brand"]` with `ignore_excluded` + `Share of Category` + `totals`.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "Category Total",
                    "lod": {"exclude": ["Brand"], "query_filters": "ignore_excluded"}
                },
                {"calculation": true, "alias": "Share of Category", "sql": "[Revenue] / nullif([Category Total], 0)"}
            ],
            "filters": [
                {"field": "Brand", "predicate": "equals", "value": "Acme"},
                {"field": "State", "predicate": "equals", "value": "CA"}
            ],
            "totals": [["Category"]]
        }),
    )
    .unwrap();
    // Both CTEs have State='ca', only the detail CTE has Brand='acme'.
    assert_eq!(p.sql.to_lowercase().matches("'ca'").count(), 2, "SQL:\n{}", p.sql);
    assert_eq!(p.sql.to_lowercase().matches("'acme'").count(), 1, "SQL:\n{}", p.sql);
    // At total level [Category], Brand is dropped so `exclude: ["Brand"]` simplified cleanly!
    assert_eq!(p.totals.len(), 1);
    assert!(p.totals[0].absent.is_empty(), "absent: {:?}", p.totals[0].absent);

    // 2. Excluding all projected dims emits CROSS JOIN.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
                {"field": "Revenue", "alias": "Grand Total", "lod": {"exclude": ["Category"]}}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("CROSS JOIN"), "SQL:\n{}", p.sql);
}

#[test]
fn lod_fixed_entity_dimension_coarse_total_and_3cte_rollup() {
    let model = build_mini_model("fixed");

    // 1. Sub-mode 1: `Spend Tier` entity dimension with `WHERE customer_id IS NOT NULL`, plain `=`, `LEFT JOIN`.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 500 then 'VIP' else 'Standard' end",
                    "lod": {"fixed": ["Customer ID"]}
                },
                {"field": "Revenue"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("IS NOT NULL"), "entity CTE filters NULL keys:\n{}", p.sql);
    assert!(p.sql.contains("LEFT JOIN"), "1:1 LEFT JOIN:\n{}", p.sql);
    assert!(!p.sql.contains("COALESCE("), "plain = join (not NULL-safe) on entity CTE:\n{}", p.sql);
    assert_eq!(p.columns[0].kind, "dimension");

    // 2. Sub-mode 1 + `temporalize` sibling: `apply` shifts entity CTE date filters; `ignore` shares one CTE.
    let p_apply = plan_mini(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 500 then 'VIP' else 'Standard' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "apply"}
                },
                {"field": "Revenue", "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]}
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    )
    .unwrap();
    assert_eq!(p_apply.sql.matches("IS NOT NULL").count(), 2, "period-relative entity CTEs (2024 & 2023):\n{}", p_apply.sql);

    let p_ignore = plan_mini(
        &model,
        json!({
            "projections": [
                {
                    "calculation": true,
                    "alias": "Spend Tier",
                    "data_type": "string",
                    "sql": "case when [Revenue] > 500 then 'VIP' else 'Standard' end",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
                },
                {"field": "Revenue", "decorators": [{"type": "temporalize", "transform": "year_over_year", "percent_change": true}]}
            ],
            "filters": [{"field": "Order Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}]
        }),
    )
    .unwrap();
    assert_eq!(p_ignore.sql.matches("IS NOT NULL").count(), 1, "shared lifetime entity CTE:\n{}", p_ignore.sql);

    // 3. Sub-mode 3: `State, avg([Revenue])` with `fixed: ["Customer ID"]` -> 3-CTE pattern.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {
                    "calculation": true,
                    "alias": "Avg Lifetime Spend",
                    "sql": "avg([Revenue])",
                    "lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
                }
            ],
            "filters": [{"field": "State", "predicate": "equals", "value": "CA"}]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("IS NOT NULL") && p.sql.contains("LEFT JOIN"), "3-CTE fixed rollup:\n{}", p.sql);
}

#[test]
fn lod_validation_guards_and_to_spec_round_trip() {
    let model = build_mini_model("guards");

    // 1. Missing alias refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "lod": {"exclude": ["Category"]}}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("alias"), "{err}");

    // 2. `exclude` unprojected dimension refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "Bad", "lod": {"exclude": ["Brand"]}}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("not projected"), "{err}");

    // 3. `fixed` on plain measure with unprojected dim refused (points to aggregating calc).
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "State"},
                {"field": "Revenue", "alias": "Bad", "lod": {"fixed": ["Customer ID"]}}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("not projected") && err.contains("aggregating calculation"), "{err}");

    // 4. `ignore_excluded` inside OR branch refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue", "alias": "Cat Tot", "lod": {"exclude": ["Brand"], "query_filters": "ignore_excluded"}}
            ],
            "filters": {
                "or": [
                    {"field": "Brand", "predicate": "equals", "value": "Acme"},
                    {"field": "State", "predicate": "equals", "value": "CA"}
                ]
            }
        }),
    )
    .unwrap_err();
    assert!(err.contains("OR"), "{err}");

    // 5. `contribute` on `lod: exclude` refused in v1.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {
                    "field": "Revenue",
                    "alias": "Bad",
                    "lod": {"exclude": ["Brand"]},
                    "decorators": [{"type": "contribute"}]
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("not supported"), "{err}");

    // 6. `to_spec()` round-trip preserves `lod`.
    let dialects = Dialects::builtin();
    let base = dialects.base().unwrap();
    let spec = zsql_spec::Spec::from_value(json!({
        "projections": [
            {"field": "State"},
            {"calculation": true, "alias": "Avg Cust", "sql": "avg([Revenue])", "lod": {"include": ["Customer ID"], "query_filters": "ignore"}}
        ]
    }))
    .unwrap();
    let q1 = zsql_spec::lower(&spec, &model, &base).unwrap();
    let spec2 = q1.to_spec();
    let q2 = zsql_spec::lower(&spec2, &model, &base).unwrap();
    assert_eq!(q1.projections[1].lod, q2.projections[1].lod);
}
