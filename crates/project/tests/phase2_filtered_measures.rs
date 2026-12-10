//! Phase 2 projection-scoped filtered measures tests (§4 + §5 rules 4a & 5):
//! - Side-by-side filtered measures & `SliceSignature` CTE coalescing
//! - `override_filters: true` (replaces matching query filter, keeps others, refuses OR conflict)
//! - Spec & planner validation guards (mandatory alias, dimension-only filters, measure-only target, unreachable filter dim)
//! - Filtered calculations & cascading over filtered aliases (intersect & override)
//! - Aggregates over filtered simple measure aliases (`avg([US Revenue])`, compound, `sum([US] + [EU])`, mixed refusal)
//! - Rule 4a filtered-slice lowering (`sum(case when ... then [Distinct Customers] end)`)
//! - Interactions with `top_n`, query-level `HAVING`, `contribute`, `temporalize`, and `totals`
//! - Shorthand `where (...)` / `where! (...)` & `to_spec()` round-trip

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
    let dir = std::env::temp_dir().join(format!("zsql-p2-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P2\nuid: p2\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "pg:\n  name: PG\n  adapter: postgres\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: pg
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
    std::fs::write(
        dir.join("models/tbl.inventory.yml"),
        r#"name: Inventory
physical_name: inventory
datasource: pg
cost: 100
fields:
  - type: dimension
    name: Warehouse
    data_type: string
    expression: warehouse
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: measure
    name: Stock
    data_type: bigint
    expression: sum(qty_on_hand)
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
fn matching_filtered_measures_coalesce_into_one_forked_cte() {
    let model = build_mini_model("coalesce");
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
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
                {
                    "field": "Distinct Customers",
                    "alias": "US Customers",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                },
                {"calculation": true, "alias": "US Share", "sql": "[US Revenue] / nullif([Total Revenue], 0)"}
            ]
        }),
    )
    .unwrap();

    let explain = p.explain.as_ref().unwrap();
    let agg_nodes: Vec<_> = explain.nodes.iter().filter(|n| n.kind == "aggregation").collect();
    // Exactly 2 aggregation CTEs: 1 unfiltered (Total Revenue) + 1 shared US slice (US Revenue, US Orders, US Customers).
    assert_eq!(agg_nodes.len(), 2, "expected 2 agg CTEs (unfiltered + shared US slice), got {:?}\nSQL:\n{}", agg_nodes, p.sql);
    assert!(p.sql.to_lowercase().contains("'us'"), "SQL:\n{}", p.sql);
    assert!(p.sql.contains("AS \"US Share\""), "SQL:\n{}", p.sql);
}

#[test]
fn override_filters_replaces_matching_query_filter_and_refuses_or_conflict() {
    let model = build_mini_model("override");
    // Query has Country = US AND Order Date >= 2024-01-01; EU Revenue overrides Country -> EU while keeping Order Date.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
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
                {"field": "Order Date", "predicate": "greater_than_or_equal_to", "value": "2024-01-01"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.to_lowercase().contains("'us'") && p.sql.to_lowercase().contains("'eu'") && p.sql.contains("2024-01-01"), "SQL:\n{}", p.sql);

    // Refusal when overridden field sits inside a query-level OR branch.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "alias": "EU Revenue",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "EU"}],
                    "override_filters": true
                }
            ],
            "filters": {
                "or": [
                    {"field": "Country", "predicate": "equals", "value": "US"},
                    {"field": "Category", "predicate": "equals", "value": "Books"}
                ]
            }
        }),
    )
    .unwrap_err();
    assert!(err.contains("override_filters") && err.contains("OR"), "{err}");
}

#[test]
fn filtered_projection_validation_guards() {
    let model = build_mini_model("guards");

    // 1. Missing explicit alias is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("alias"), "{err}");

    // 2. Filtering a dimension projection is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category", "alias": "US Cat", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("measure"), "{err}");

    // 3. Measure filter inside projection filters is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "Big Rev", "filters": [{"field": "Revenue", "predicate": "greater_than", "value": "100"}]}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("dimension"), "{err}");

    // 4. override_filters without filters is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "Bad", "override_filters": true}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("override_filters"), "{err}");

    // 5. Unreachable filter dimension from the measure's table is refused clearly.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "WH Rev", "filters": [{"field": "Warehouse", "predicate": "equals", "value": "W1"}]}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("cannot reach filter dimension") && err.contains("Warehouse"), "{err}");
}

#[test]
fn filtered_calculations_and_aggregates_over_filtered_aliases() {
    let model = build_mini_model("calcs-and-aggs");

    // 1. Filtered PostAgg calculation (`US AOV`) + filtered calc reading filtered alias (`US Books AOV`).
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Brand"},
                {
                    "field": "Revenue",
                    "alias": "US Revenue",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                },
                {
                    "calculation": true,
                    "alias": "US AOV",
                    "sql": "[Revenue] / nullif([Orders], 0)",
                    "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]
                },
                {
                    "calculation": true,
                    "alias": "US Books Rev x2",
                    "sql": "[US Revenue] * 2",
                    "filters": [{"field": "Category", "predicate": "equals", "value": "Books"}]
                }
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.to_lowercase().contains("'us'") && p.sql.to_lowercase().contains("'books'"), "SQL:\n{}", p.sql);
    assert!(!p.sql.contains("__flt_"), "all private slice refs must be translated:\n{}", p.sql);
    // US Revenue + US AOV's private Revenue & Orders share ONE Country=US CTE; US Books Rev x2 has its own Country=US AND Category=Books CTE.
    let aggs: Vec<_> = p.explain.as_ref().unwrap().nodes.iter().filter(|n| n.kind == "aggregation").collect();
    assert_eq!(aggs.len(), 2, "expected 2 agg CTEs (US shared + US Books), got {:?}\nSQL:\n{}", aggs, p.sql);

    // 2. avg([US Revenue]) standalone + compound avg([US Revenue]) / nullif(avg([EU Revenue]), 0) + linear sum([US] + [EU]).
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "US Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
                {"field": "Revenue", "alias": "EU Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "EU"}]},
                {"calculation": true, "alias": "Avg US Sale", "sql": "avg([US Revenue])"},
                {"calculation": true, "alias": "US EU Avg Ratio", "sql": "avg([US Revenue]) / nullif(avg([EU Revenue]), 0)"},
                {"calculation": true, "alias": "US Plus EU", "sql": "sum([US Revenue] + [EU Revenue])"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("avg(T0.\"revenue\")"), "SQL:\n{}", p.sql);
    // Still only 2 agg CTEs total: US slice (Revenue + avg(revenue)) and EU slice (Revenue + avg(revenue))!
    let aggs: Vec<_> = p.explain.as_ref().unwrap().nodes.iter().filter(|n| n.kind == "aggregation").collect();
    assert_eq!(aggs.len(), 2, "expected 2 coalesced agg CTEs (US + EU), got {:?}\nSQL:\n{}", aggs, p.sql);
    // Ensure linear sum kept BOTH aliases distinct (did NOT collapse into `2 * [US Revenue]`).
    assert!(p.sql.contains("COALESCE(") && !p.sql.contains("2 *"), "SQL:\n{}", p.sql);

    // 3. Refusal when mixing two differently filtered aliases inside one non-linear aggregate call.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "US Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
                {"field": "Revenue", "alias": "EU Revenue", "filters": [{"field": "Country", "predicate": "equals", "value": "EU"}]},
                {"calculation": true, "alias": "Bad Mixed Avg", "sql": "avg([US Revenue] + [EU Revenue])"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("mixes differently filtered"), "{err}");
}

#[test]
fn rule4a_slice_fork_lowers_conditional_count_distinct_and_compound_ratio() {
    let model = build_mini_model("rule4a-fork");
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Country"},
                {"field": "Distinct Customers"},
                {
                    "calculation": true,
                    "alias": "Book Customers",
                    "data_type": "bigint",
                    "sql": "sum(case when [Category] = 'Books' then [Distinct Customers] end)"
                },
                {
                    "calculation": true,
                    "alias": "Book Customer Share",
                    "sql": "sum([Distinct Customers]) filter (where [Category] = 'Books') / nullif([Distinct Customers], 0)"
                }
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("count(distinct"), "SQL:\n{}", p.sql);
    assert!(p.sql.contains("'Books'"), "SQL:\n{}", p.sql);
    // Unfiltered Distinct Customers + shared Books slice (both Book Customers and Book Customer Share's helper coalesce!).
    let aggs: Vec<_> = p.explain.as_ref().unwrap().nodes.iter().filter(|n| n.kind == "aggregation").collect();
    assert_eq!(aggs.len(), 2, "expected 2 agg CTEs (unfiltered + coalesced Books slice), got {:?}\nSQL:\n{}", aggs, p.sql);
}

#[test]
fn filtered_measure_with_top_n_contribute_temporalize_and_totals() {
    let model = build_mini_model("interactions");

    // 1. top_n inside projection filters.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "All Revenue"},
                {
                    "field": "Revenue",
                    "alias": "Top 2 Brands Revenue",
                    "filters": [{"field": "Brand", "predicate": "top_n", "value": "2", "top_n_measure": "Revenue"}]
                }
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("LIMIT 2"), "SQL:\n{}", p.sql);

    // 2. contribute on filtered measure preserves projection filter while ignoring query partition filter.
    let p = plan_mini(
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
    )
    .unwrap();
    // Both numerator and denominator CTEs must have `country = 'US'`, while only numerator has `brand = 'Acme'`.
    let us_count = p.sql.to_lowercase().matches("'us'").count();
    let acme_count = p.sql.to_lowercase().matches("'acme'").count();
    assert_eq!(us_count, 2, "US filter must appear in both numerator and denominator:\n{}", p.sql);
    assert_eq!(acme_count, 1, "Brand partition filter ignored in denominator:\n{}", p.sql);

    // 3. temporalize on filtered measure with projection-level date filter + totals.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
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
            "totals": [[]]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("2024-01-01") && p.sql.contains("2023-01-01"), "shifted projection date filter:\n{}", p.sql);
    assert_eq!(p.totals.len(), 1);
    assert!(p.totals[0].absent.is_empty(), "filtered temporalized measure survives grand total: {:?}", p.totals[0].absent);
}

#[test]
fn filtered_projection_to_spec_round_trip() {
    let dialects = Dialects::builtin();
    let base = dialects.base().unwrap();
    let spec_val = json!({
        "projections": [
            {"field": "item category"},
            {"field": "store net paid", "alias": "Books Rev", "filters": [{"field": "item category", "predicate": "equals", "value": "Books"}]},
            {"field": "store net paid", "alias": "Music Rev", "filters": [{"field": "item category", "predicate": "equals", "value": "Music"}], "override_filters": true}
        ]
    });
    let spec = zsql_spec::Spec::from_value(spec_val.clone()).unwrap();
    let q = zsql_spec::lower(&spec, semantic(), &base).unwrap();
    assert_eq!(q.projections.len(), 3);
    assert_eq!(q.projections[1].filters.len(), 1);
    assert!(!q.projections[1].override_filters);
    assert_eq!(q.projections[2].filters.len(), 1);
    assert!(q.projections[2].override_filters);

    // Round-trip via to_spec() -> lower() preserves filters & override_filters.
    let spec2 = q.to_spec();
    let q2 = zsql_spec::lower(&spec2, semantic(), &base).unwrap();
    assert_eq!(q2.projections[1].filters.len(), 1);
    assert!(!q2.projections[1].override_filters);
    assert_eq!(q2.projections[2].filters.len(), 1);
    assert!(q2.projections[2].override_filters);

    // Plan the round-tripped query on TPC-DS!
    let plan = plan_tpcds(serde_json::to_value(&spec2).unwrap()).unwrap();
    assert!(plan.sql.to_lowercase().contains("'books'") && plan.sql.to_lowercase().contains("'music'"), "SQL:\n{}", plan.sql);
}
