//! Phase 1 calculation engine tests:
//! - Order-independent `CalcKind::{Dimension, Aggregate, PostAgg}` + cycle refusal + self-name binding
//! - Row-grain pushdown (`avg`, `max`, `stddev`, `percentile_cont`, conditional `sum`/`avg`/`count(*)`)
//! - Linear `sum` distribution with all-NULL guard & single-table additive constant
//! - Pure Structure Default Grain (Rules 4a, 4b, 4c, 4d) + `FILTER (WHERE ...)` + `/explain` `inferred_lods`
//! - Zero-field `count(*)` ambiguity guard & `hints` disambiguation
//! - Aggregates over `Dimension` calc alias & refusal over `PostAgg` calc alias
//! - `PostAgg` projected-dimension guard & decorated dimension resolution (`Reference::Proj`)

use serde_json::json;
use std::path::PathBuf;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_planner::Plan;
use zsql_semantic::SemanticModel;
use zsql_spec::CalcKind;

fn semantic() -> &'static SemanticModel {
    static MODEL: OnceLock<SemanticModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
        let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
        SemanticModel::build(loaded.snapshot).unwrap()
    })
}

fn lower_tpcds(spec: serde_json::Value) -> Result<zsql_spec::Query, String> {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    zsql_spec::lower(&spec, semantic(), &base).map_err(|e| e.to_string())
}

fn plan_tpcds(spec: serde_json::Value) -> Result<Plan, String> {
    let dialects = Dialects::builtin();
    let q = lower_tpcds(spec)?;
    zsql_planner::Planner::new(semantic(), &dialects, None)
        .plan_query_explained(q, None, true)
        .map_err(|e| e.to_string())
}

fn build_mini_model(name: &str) -> SemanticModel {
    let dir = std::env::temp_dir().join(format!("zsql-p1-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P1\nuid: p1\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "pg:\n  name: PG\n  adapter: postgres\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: pg
cost: 100
fields:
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
    name: Avg Price
    data_type: decimal
    expression: avg(unit_price)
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
fn order_independent_calc_kind_and_self_named_calc_and_cycle_refusal() {
    // Earlier calc references later calc; both classify as PostAgg.
    let q = lower_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Quad", "sql": "[Double] * 2"},
            {"calculation": true, "alias": "Double", "sql": "[Store Net Paid]@m * 2"}
        ]
    }))
    .unwrap();
    assert_eq!(q.projections[1].calc_kind, Some(CalcKind::PostAgg));
    assert_eq!(q.projections[2].calc_kind, Some(CalcKind::PostAgg));

    // Self-named calc binds to model field rather than creating a self-cycle.
    let q = lower_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Store Net Paid", "sql": "[Store Net Paid] * 1.1"}
        ]
    }))
    .unwrap();
    assert_eq!(q.projections[1].calc_kind, Some(CalcKind::PostAgg));
    assert!(q.projections[1].projection_refs.is_empty());
    assert_eq!(q.projections[1].measure_refs.len(), 1);

    // True cycle A -> B -> A is refused cleanly.
    let err = lower_tpcds(json!({
        "projections": [
            {"calculation": true, "alias": "A", "sql": "[B] + 1"},
            {"calculation": true, "alias": "B", "sql": "[A] + 1"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("Circular calculation reference"), "{err}");

    // Window OVER (...) classifies as PostAgg (not Aggregate, not Dimension).
    let q = lower_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Win", "sql": "sum([Store Net Paid]@m) over (order by [Item Category]@d)"}
        ]
    }))
    .unwrap();
    assert_eq!(q.projections[1].calc_kind, Some(CalcKind::PostAgg));
}

#[test]
fn row_grain_pushdown_for_any_outer_agg_and_avg_guards() {
    let model = build_mini_model("row-push");

    // avg([Gross]), max([Gross]), stddev([Gross]), percentile_cont over sum(gross)
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Avg Gross", "sql": "avg([Gross])"},
                {"calculation": true, "alias": "Max Gross", "sql": "max([Gross])"},
                {"calculation": true, "alias": "Std Gross", "sql": "stddev([Gross])"},
                {"calculation": true, "alias": "P50 Gross", "sql": "percentile_cont(0.5) within group (order by [Gross])"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("avg(T0.\"gross\")"), "{}", p.sql);
    assert!(p.sql.contains("max(T0.\"gross\")"), "{}", p.sql);
    assert!(p.sql.contains("stddev(T0.\"gross\")"), "{}", p.sql);
    assert!(p.sql.contains("percentile_cont(0.5) within group (order by T0.\"gross\")"), "{}", p.sql);
    assert!(!p.sql.contains("WITH"), "single-pass SQL:\n{}", p.sql);

    // Same-aggregate conditional avg(case when ... then [Avg Price] end) unwraps avg(unit_price).
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Books Avg Price", "sql": "avg(case when [Category] = 'Books' then [Avg Price] end)"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("avg(case when T0.\"category\" = 'Books' then T0.\"unit_price\" end)"), "{}", p.sql);

    // Cross-aggregate override sum([Avg Price]) is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Bad", "sql": "sum([Avg Price])"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("avg(...)"), "{err}");

    // Conditional sum(case when ... then [Orders] end) unwraps count(*) -> 1.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Books Orders", "sql": "sum(case when [Category] = 'Books' then [Orders] end)"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("sum(case when T0.\"category\" = 'Books' then 1 end)"), "{}", p.sql);

    // Non-unwrappable count(distinct) refused for avg([Distinct Customers]).
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Bad", "sql": "avg([Distinct Customers])"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("DISTINCT"), "{err}");
}

#[test]
fn linear_sum_distribution_and_cross_fact_constant_refusal() {
    let model = build_mini_model("lin-sum");

    // Same-table linear sum distributes with all-NULL guard.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Net", "sql": "sum([Gross] - [Discount])"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("CASE WHEN sum(T0.\"gross\") IS NULL AND sum(T0.\"discount\") IS NULL THEN NULL"), "{}", p.sql);
    assert!(p.sql.contains("COALESCE(sum(T0.\"gross\"), 0) - COALESCE(sum(T0.\"discount\"), 0)"), "{}", p.sql);

    // Single-table additive constant distributes via count(*).
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Shifted", "sql": "sum(2 * [Gross] + 1)"}
            ]
        }),
    )
    .unwrap();
    assert!(p.sql.contains("count(*)"), "{}", p.sql);
    assert!(p.sql.contains("2 * COALESCE(sum(T0.\"gross\"), 0)"), "{}", p.sql);

    // Cross-fact linear sum works; cross-fact additive constant is refused.
    let p = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Combined", "sql": "sum([Store Net Paid] + [Catalog Net Paid])"}
        ]
    }))
    .unwrap();
    assert!(p.sql.contains("CASE WHEN"), "{}", p.sql);
    assert!(p.sql.contains("COALESCE("), "{}", p.sql);

    let err = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Bad Const", "sql": "sum([Store Net Paid] + [Catalog Net Paid] + 1)"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("additive constant"), "{err}");

    // Non-linear cross-fact avg([Store] + [Catalog]) is refused.
    let err = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Bad Cross Avg", "sql": "avg([Store Net Paid] + [Catalog Net Paid])"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("different tables"), "{err}");
}

#[test]
fn pure_structure_default_grain_4c_and_4d_and_explain_inferred_lod() {
    // 4c with top-level pure-dim AND conjunct pushed to inner WHERE + FILTER normalization + /explain.
    let p = plan_tpcds(json!({
        "projections": [
            {"field": "store net paid"},
            {"calculation": true, "alias": "Big Book Buyers", "data_type": "integer",
             "sql": "count(distinct [Customer ID]@d) filter (where [Item Category]@d in ('Books', 'Music') and [Store Net Paid]@m > 100)"}
        ]
    }))
    .unwrap();
    assert!(p.sql.contains("in ('Books', 'Music')"), "pure-dim conjunct pushed to inner WHERE:\n{}", p.sql);
    assert!(!p.sql.contains("filter (where"), "FILTER normalized to portable CASE WHEN:\n{}", p.sql);
    let explain = p.explain.as_ref().unwrap();
    assert!(
        explain
            .inferred_lods
            .iter()
            .any(|l| l.calculation == "Big Book Buyers" && l.inferred_lod == json!({"include": ["Customer ID"]})),
        "explain reports inferred_lod: {:?}",
        explain.inferred_lods
    );

    // 4d refusal: condition-only dim coupled with measure predicate across OR.
    let err = plan_tpcds(json!({
        "projections": [
            {"calculation": true, "alias": "Mixed", "data_type": "integer",
             "sql": "count(distinct case when [Item Category]@d = 'Books' or [Store Net Paid]@m > 100 then [Customer ID]@d end)"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("mixes condition-only dimension"), "{err}");
}

#[test]
fn zero_field_count_star_disambiguation_and_alias_aggregates() {
    // Ambiguous count(*) with no measure and no hints is refused.
    let err = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Rows", "data_type": "bigint", "sql": "count(*)"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("no field references") && err.contains("hints"), "{err}");

    // Unambiguous with a single model measure.
    let p = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"field": "store net paid"},
            {"calculation": true, "alias": "Rows", "data_type": "bigint", "sql": "count(*)"}
        ]
    }))
    .unwrap();
    assert!(p.sql.contains("count(*) AS \"Rows\""), "{}", p.sql);
    assert!(!p.sql.contains("WITH"), "{}", p.sql);

    // Unambiguous with explicit hints.
    let p = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Rows", "data_type": "bigint", "sql": "count(*)"}
        ],
        "hints": ["store-sales"]
    }))
    .unwrap();
    assert!(p.sql.contains("count(*) AS \"Rows\""), "{}", p.sql);
    assert!(p.sql.contains("store_sales"), "{}", p.sql);

    // Aggregate over a Dimension calc alias inlines the Dimension calc.
    let p = plan_tpcds(json!({
        "projections": [
            {"calculation": true, "alias": "Cat Upper", "data_type": "string", "sql": "upper([Item Category]@d)"},
            {"calculation": true, "alias": "Unique Upper", "data_type": "integer", "sql": "count(distinct [Cat Upper])"}
        ]
    }))
    .unwrap();
    assert!(p.sql.contains("count(distinct (upper(T"), "{}", p.sql);

    // Aggregate over a PostAgg calc alias without lod is refused.
    let err = plan_tpcds(json!({
        "projections": [
            {"field": "item category"},
            {"calculation": true, "alias": "Double", "sql": "[Store Net Paid]@m * 2"},
            {"calculation": true, "alias": "Avg Double", "sql": "avg([Double])"}
        ]
    }))
    .unwrap_err();
    assert!(err.contains("post-aggregation calculation"), "{err}");
}

#[test]
fn postagg_projected_dimension_guard_and_decorated_date_resolution() {
    let model = build_mini_model("postagg-guard");

    // Unprojected dimension in PostAgg is refused (closes grain-explosion bug).
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Books Only", "sql": "case when [Category] = 'Books' then [Gross] end"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("does not project") && err.contains("Category"), "{err}");

    // Decorated projected dim `month(Order Date)`:
    // - PostAgg resolves `[Order Date]` via Reference::Proj to DATE_TRUNC('month', ...).
    // - Dimension calc resolves `[Order Date]` to raw `T0."order_date"`.
    let p = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"calculation": true, "alias": "H2 Gross", "sql": "case when [Order Date] >= '2024-06-01' then [Gross] end"}
            ]
        }),
    )
    .unwrap();
    assert!(!p.sql.contains("WITH"), "single-pass inlined:\n{}", p.sql);
    assert!(
        p.sql.contains("DATE_TRUNC('month', T0.\"order_date\")::DATE")
            && p.sql.contains("then sum(T0.\"gross\") end AS \"H2 Gross\""),
        "PostAgg reads decorated date:\n{}",
        p.sql
    );

    // Ambiguous bare `[Order Date]` when projected twice with different decorators is refused.
    let err = plan_mini(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "year"}]},
                {"calculation": true, "alias": "H2 Gross", "sql": "case when [Order Date] >= '2024-06-01' then [Gross] end"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err.contains("projected multiple times"), "{err}");
}
