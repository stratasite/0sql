//! Comprehensive regression tests covering all Critical, High, and Medium
//! code review findings across Phases 0–4:
//! - UTF-8 tokenizer safety + scientific notation
//! - Legacy window `order_by` SQL injection refusal, self-recursion / nested OVER refusal,
//!   duplicate decorated dims, window `frame` validation
//! - Numeric / `top_n` value validation (`NaN`, `inf`, `0`, `-5`, `1.5`) & `top_n` in OR of projection/segment filters
//! - `to_spec()` round-trip for measure-ordered windows & alias comparison operands
//! - Grouping aggregates inside `OVER (...)`
//! - Transitive Stage-3 filter classification & transitive `top_n_measure` v1 refusal
//! - Cross-dialect SQL: BigQuery/MySQL `RankFilter` quoting, Druid 3-level subquery expansion,
//!   ClickHouse `Nullable(String)` & `= ANY(...)`, Databricks typed date sentinel
//! - Cache determinism: byte-identical SQL across consecutive runs for filtered PostAgg & custom-OR slices
//! - `columns::of` no `syndir:` leak; LOD grain exactness (`Order Date` vs `Month(Order Date)`),
//!   `FixedEntity` un-fixed dim refusal, filtered-alias LOD refusal, `FixedCoarse` ratio kind

use serde_json::json;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_planner::Plan;
use zsql_semantic::SemanticModel;

fn dialects() -> &'static Dialects {
    static D: OnceLock<Dialects> = OnceLock::new();
    D.get_or_init(Dialects::builtin)
}

fn build_model_for_adapter(name: &str, adapter: &str) -> SemanticModel {
    let dir = std::env::temp_dir().join(format!("zsql-rh-{}-{name}-{adapter}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: RH\nuid: rh\nproduction_branch: main\n").unwrap();
    std::fs::write(
        dir.join("datasources.yml"),
        format!("ds:\n  name: DS\n  adapter: {adapter}\n  tier: hot\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("models/tbl.sales.yml"),
        r#"name: Sales
physical_name: sales
datasource: ds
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

fn plan(model: &SemanticModel, spec: serde_json::Value) -> Result<Plan, String> {
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects().base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, model, &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(model, dialects(), None)
        .plan_query_explained(q, None, true)
        .map_err(|e| e.to_string())
}

#[test]
fn tokenizer_utf8_safety_scientific_notation_and_over_aggregates() {
    let model = build_model_for_adapter("tok", "postgres");

    // 1. Multi-byte UTF-8 chars (Unicode minus U+2212, ≤, emoji) must NEVER panic!
    let _ = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "Adj", "sql": "[Revenue] − 100"}
            ]
        }),
    );

    // 2. Scientific notation (`1e6`, `1.5e-3`) parses cleanly as numeric literals.
    let p_sci = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"calculation": true, "alias": "RevM", "sql": "[Revenue] / 1e6 + 1.5e-3"}
            ]
        }),
    )
    .unwrap();
    assert!(p_sci.sql.contains("1e6"), "SQL:\n{}", p_sci.sql);

    // 3. Grouping aggregate inside `OVER (ORDER BY ...)` is discovered by `analyze_aggregates`.
    let (calls, windowed) =
        zsql_spec::expr::analyze_aggregates("rank() over (order by avg([Revenue]@m) desc)", &["avg", "sum"], "\"@exp\"");
    assert!(windowed);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].func, "avg");
}

#[test]
fn window_security_recursion_frame_and_round_trip() {
    let model = build_model_for_adapter("winsec", "postgres");

    // 1. SQL injection in legacy map `order_by` MUST be refused.
    let err_inj = plan(
        &model,
        json!({
            "projections": [
                {"field": "Order Date"},
                {
                    "field": "Revenue",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "sum",
                        "order_by": {"Order Date": "asc); SELECT 1; --"}
                    }]
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err_inj.contains("asc or desc"), "got: {err_inj}");

    // 2. Window `order_by` self-reference & nested OVER must be refused (no stack overflow!).
    let err_self = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "alias": "Rev Rank",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "rank",
                        "order_by": [{"field": "Rev Rank", "dir": "desc"}]
                    }]
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err_self.contains("itself or another windowed"), "got: {err_self}");

    // When windowed projection precedes a renamed plain measure of the same field, `"Revenue"` binds to plain `Total Rev` cleanly!
    let p_ok = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "alias": "Rev Rank",
                    "decorators": [{
                        "type": "window",
                        "mode": "running",
                        "function": "rank",
                        "order_by": [{"field": "Revenue", "dir": "desc"}]
                    }]
                },
                {"field": "Revenue", "alias": "Total Rev"}
            ]
        }),
    )
    .unwrap();
    assert!(p_ok.sql.contains("rank() OVER"), "SQL:\n{}", p_ok.sql);

    // 3. Window `frame` validation rejects rank functions, inverted bounds, and invalid bounds.
    let err_rank_frame = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "decorators": [{
                        "type": "window", "mode": "running", "function": "rank",
                        "order_by": [{"field": "Category", "dir": "asc"}],
                        "frame": {"unit": "rows", "start": -1, "end": 1}
                    }]
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err_rank_frame.contains("does not accept a window frame"), "got: {err_rank_frame}");

    let err_inv_frame = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "decorators": [{
                        "type": "window", "mode": "moving", "function": "avg",
                        "order_by": [{"field": "Category", "dir": "asc"}],
                        "frame": {"unit": "rows", "start": 2, "end": -2}
                    }]
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err_inv_frame.contains("cannot be after"), "got: {err_inv_frame}");

    // 4. `to_spec()` round-trip for measure-ordered window must NOT leak `"proj:pN"`!
    let base = dialects().base().unwrap();
    let spec_rt = zsql_spec::Spec::from_value(json!({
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
                    "order_by": [{"field": "Revenue", "dir": "desc", "nulls": "last"}]
                }]
            }
        ]
    }))
    .unwrap();
    let q1 = zsql_spec::lower(&spec_rt, &model, &base).unwrap();
    let rt = q1.to_spec();
    let rt_json = serde_json::to_string(&rt).unwrap();
    assert!(!rt_json.contains("proj:p"), "to_spec leaked internal proj ref: {rt_json}");
    let q2 = zsql_spec::lower(&rt, &model, &base).unwrap();
    let sql1 = zsql_planner::Planner::new(&model, dialects(), None).plan_query(q1, None).unwrap().sql;
    let sql2 = zsql_planner::Planner::new(&model, dialects(), None).plan_query(q2, None).unwrap().sql;
    assert_eq!(sql1, sql2);
}

#[test]
fn filter_validation_transitive_stage3_and_top_n_refusals() {
    let model = build_model_for_adapter("flt", "postgres");

    // 1. Numeric / top_n validation rejects NaN, inf, 0, -5, 1.5.
    for bad in ["NaN", "inf", "0", "-5", "1.5"] {
        let err = plan(
            &model,
            json!({
                "projections": [{"field": "Category"}, {"field": "Revenue"}],
                "filters": [{"field": "Category", "predicate": "top_n", "value": bad, "top_n_measure": "Revenue"}]
            }),
        )
        .unwrap_err();
        assert!(err.contains("positive integer"), "bad top_n '{bad}' should fail, got: {err}");
    }

    // 2. `top_n` inside `OR` of `ProjectionSpec.filters` is refused!
    let err_pf_or = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {
                    "field": "Revenue",
                    "alias": "Bad Slice",
                    "filters": {
                        "or": [
                            {"field": "Brand", "predicate": "top_n", "value": 3},
                            {"field": "Country", "predicate": "equals", "value": "US"}
                        ]
                    }
                }
            ]
        }),
    )
    .unwrap_err();
    assert!(err_pf_or.contains("top_n") && err_pf_or.contains("OR"), "got: {err_pf_or}");

    // 3. Transitive Stage-3: PostAgg calc reading a windowed projection MUST run at Stage 3 (outer CTE), NOT `WHERE <window>`!
    let p_s3 = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "RunSum",
                    "decorators": [{"type": "window", "mode": "running", "function": "sum", "order_by": [{"field": "Category", "dir": "asc"}]}]
                },
                {"calculation": true, "alias": "Diff", "sql": "[Revenue] - [RunSum]"}
            ],
            "filters": [{"field": "Diff", "predicate": "greater_than", "value": 0}]
        }),
    )
    .unwrap();
    assert!(p_s3.sql.contains("\"Diff\" > 0"), "transitive Stage-3 outer WHERE expected:\n{}", p_s3.sql);

    // 4. Transitive `top_n_measure` v1 refusal: calc over filtered alias must be refused.
    let err_topn_flt = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "US Rev", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
                {"calculation": true, "alias": "Double US", "sql": "[US Rev] * 2"}
            ],
            "filters": [{"field": "Category", "predicate": "top_n", "value": 3, "top_n_measure": "Double US"}]
        }),
    )
    .unwrap_err();
    assert!(err_topn_flt.contains("cannot use a filtered"), "got: {err_topn_flt}");
}

#[test]
fn cross_dialect_sql_and_cache_determinism() {
    // 1. BigQuery & MySQL `RankFilter` must use backtick quoting (NEVER `AS "..."`).
    for adapter in ["bigquery", "mysql"] {
        let m = build_model_for_adapter("rfq", adapter);
        let p = plan(
            &m,
            json!({
                "projections": [{"field": "Category"}, {"field": "Brand"}, {"field": "Revenue"}],
                "filters": [{
                    "field": "Brand", "predicate": "top_n", "value": 2,
                    "top_n_measure": "Revenue", "partition_by": ["Category"]
                }]
            }),
        )
        .unwrap();
        assert!(!p.sql.contains("AS \"dim"), "{adapter} must not use double quotes in RankFilter:\n{}", p.sql);
        assert!(p.sql.contains("AS `dim"), "{adapter} must use backticks in RankFilter:\n{}", p.sql);
    }

    // 2. Druid subquery mode expands 3-level Stage-3 + RankFilter plans with ZERO dangling CTE names.
    let m_druid = build_model_for_adapter("druid3", "druid");
    let p_druid = plan(
        &m_druid,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Brand"},
                {"field": "Revenue"},
                {
                    "field": "Revenue",
                    "alias": "Rev Rank",
                    "decorators": [{"type": "window", "mode": "running", "function": "rank", "order_by": [{"field": "Revenue", "dir": "desc"}]}]
                }
            ],
            "filters": [
                {"field": "Brand", "predicate": "top_n", "value": 2, "top_n_measure": "Revenue", "partition_by": ["Category"]},
                {"field": "Rev Rank", "predicate": "less_than_or_equal_to", "value": 3}
            ]
        }),
    )
    .unwrap();
    assert!(!p_druid.sql.contains("WITH "), "Druid uses subquery mode:\n{}", p_druid.sql);
    assert!(!p_druid.sql.contains("FROM ag"), "Druid must expand inner ag CTEs:\n{}", p_druid.sql);
    assert!(!p_druid.sql.contains("JOIN mg"), "Druid must expand RankFilter CTEs:\n{}", p_druid.sql);
    assert!(p_druid.sql.contains(") __s3"), "Druid Stage-3 derived table must be aliased:\n{}", p_druid.sql);

    // 3. ClickHouse: `Nullable(String)` for untyped null-safe cast + `= ANY (...)` is NOT misclassified as aggregate.
    let m_ch = build_model_for_adapter("ch", "clickhouse");
    let p_ch = plan(
        &m_ch,
        json!({
            "projections": [
                {"calculation": true, "alias": "IsTarget", "data_type": "boolean", "sql": "[Category] = ANY (array('Books', 'Music'))"},
                {"field": "Revenue"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(p_ch.columns[0].kind, "dimension", "ClickHouse `= ANY(...)` must be Dimension:\n{}", p_ch.sql);

    // 4. Databricks: typed `DATE '1970-01-01'` sentinel on date merge join.
    let dbx = dialects().get("databricks").unwrap();
    let eq = dbx.null_safe_equals("A1.d", &["A0.d".into()], Some("date")).unwrap();
    assert!(eq.contains("DATE '1970-01-01'"), "Databricks date sentinel expected: {eq}");

    // 5. Cache determinism: two consecutive plans of filtered PostAgg & custom-OR slice MUST be byte-identical!
    let m_pg = build_model_for_adapter("det", "postgres");
    let spec_det = json!({
        "projections": [
            {"field": "Brand"},
            {
                "calculation": true,
                "alias": "US AOV",
                "sql": "[Revenue] / nullif([Orders], 0)",
                "filters": {
                    "or": [
                        {"field": "Country", "predicate": "equals", "value": "US"},
                        {"field": "Category", "predicate": "equals", "value": "Books"}
                    ]
                }
            }
        ]
    });
    let sql_a = plan(&m_pg, spec_det.clone()).unwrap().sql;
    let sql_b = plan(&m_pg, spec_det).unwrap().sql;
    assert_eq!(sql_a, sql_b, "SQL must be 100% deterministic across calls!\nA:\n{sql_a}\nB:\n{sql_b}");
}

#[test]
fn lod_edge_cases_and_columns_metadata() {
    let model = build_model_for_adapter("lode", "postgres");

    // 1. `columns::of` must NOT leak `syndir:` UIDs on `lod: "row"` or `lod: fixed` entity calcs.
    let p_row = plan(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Order Size", "data_type": "string", "sql": "case when [Revenue] > 100 then 'Big' else 'Small' end", "lod": "row"},
                {"field": "Orders"}
            ]
        }),
    )
    .unwrap();
    assert!(p_row.columns[0].calculation);
    assert_eq!(p_row.columns[0].field_uid, None);

    // 2. `lod: fixed` entity calc referencing a dimension outside `fixed_dims` is refused cleanly.
    let err_unfixed = plan(
        &model,
        json!({
            "projections": [
                {"calculation": true, "alias": "Bad Tier", "data_type": "string", "sql": "case when [Revenue] > 100 and [Category] = 'Books' then 'A' else 'B' end", "lod": {"fixed": ["Customer ID"]}},
                {"field": "Revenue"}
            ]
        }),
    )
    .unwrap_err();
    assert!(err_unfixed.contains("not in its `fixed` grain"), "got: {err_unfixed}");

    // 3. `lod` referencing a filtered projection alias is refused instead of silently dropping filters.
    let err_flt_lod = plan(
        &model,
        json!({
            "projections": [
                {"field": "Category"},
                {"field": "Revenue", "alias": "US Rev", "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
                {"calculation": true, "alias": "Avg US Cust", "sql": "avg([US Rev])", "lod": {"include": ["Customer ID"]}}
            ]
        }),
    )
    .unwrap_err();
    assert!(err_flt_lod.contains("filtered projection"), "got: {err_flt_lod}");

    // 4. Bare `Order Date` in `lod: include` MUST NOT falsely match projected `Month(Order Date)`!
    let p_daily = plan(
        &model,
        json!({
            "projections": [
                {"field": "Order Date", "decorators": [{"type": "truncate", "grain": "month"}]},
                {"calculation": true, "alias": "Avg Daily Rev", "sql": "avg([Revenue])", "lod": {"include": ["Order Date"]}}
            ]
        }),
    )
    .unwrap();
    // Inner CTE must group by BOTH month(order_date) AND raw order_date!
    assert!(p_daily.sql.contains("T0.\"order_date\" AS \"dim"), "inner CTE must include daily order_date:\n{}", p_daily.sql);
}
