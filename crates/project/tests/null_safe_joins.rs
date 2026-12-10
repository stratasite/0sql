//! Phase 0 tests: two-equality NULL-safe join ON clauses, dialect templates
//! (`null_safe_equals`, `order_by_nulls`), and dialect-aware aggregate parsing.

use std::path::PathBuf;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

fn tpcds() -> &'static SemanticModel {
    static MODEL: OnceLock<SemanticModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
        let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
        SemanticModel::build(loaded.snapshot).unwrap()
    })
}

fn plan(spec: serde_json::Value) -> String {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).unwrap();
    let base = dialects.base().unwrap();
    let q = zsql_spec::lower(&spec, tpcds(), &base).unwrap();
    zsql_planner::Planner::new(tpcds(), &dialects, None).plan_query(q, None).unwrap().sql
}

#[test]
fn multi_fact_merge_emits_two_equality_null_safe_on_clause() {
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Store Net Paid"},
            {"field": "Catalog Net Paid"}
        ]
    }));
    assert!(
        sql.contains("COALESCE(") && sql.contains("IS NULL) = ("),
        "expected two-equality NULL-safe ON clause:\n{sql}"
    );
}

#[test]
fn three_way_chained_merge_coalesces_prior_inputs_in_both_equalities() {
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Store Net Paid"},
            {"field": "Catalog Net Paid"},
            {"field": "Inventory Quantity On Hand"}
        ]
    }));
    // Third input joins against COALESCE of the first two inputs in both equalities.
    assert!(sql.contains("COALESCE(A0.") && sql.contains(", '')"), "expected chained COALESCE with sentinel:\n{sql}");
    assert!(sql.contains(") IS NULL)"), "expected chained IS NULL equality:\n{sql}");
}

#[test]
fn top_n_join_back_uses_two_equality_null_safe_on_clause() {
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "Item Category"},
            {"field": "Store Net Paid"}
        ],
        "filters": [
            {"field": "Item Category", "predicate": "top_n", "value": 5, "top_n_measure": "Store Net Paid"}
        ]
    }));
    assert!(
        sql.contains("ON COALESCE(T1.\"i_category\", '') = COALESCE(")
            && sql.contains("AND (T1.\"i_category\" IS NULL) = ("),
        "expected NULL-safe top_n join-back:\n{sql}"
    );
}

#[test]
fn extract_and_calculation_keys_pick_safe_sentinels() {
    // Extract(month) is an integer (not a DATE), so sentinel must be 0, never a date literal.
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "Date", "decorators": [{"type": "extract", "extract": "month"}]},
            {"field": "Store Net Paid"},
            {"field": "Catalog Net Paid"}
        ]
    }));
    assert!(sql.contains(", 0) = COALESCE("), "expected integer sentinel 0 for extract(month):\n{sql}");
    assert!(!sql.contains("1970-01-01"), "extract(month) must not use a date sentinel:\n{sql}");

    // Dimension calculation has unknown output type, so it casts to text.
    let sql = plan(serde_json::json!({
        "projections": [
            {"calculation": true, "alias": "Tag", "sql": "[Item Category]@d || '!'"},
            {"field": "Store Net Paid"},
            {"field": "Catalog Net Paid"}
        ]
    }));
    assert!(sql.contains("::VARCHAR, '')"), "expected text cast fallback for calc key:\n{sql}");
}

#[test]
fn dialect_null_safe_equals_and_order_by_nulls_across_adapters() {
    let dialects = Dialects::builtin();

    // Postgres
    let pg = dialects.get("postgres").unwrap();
    assert_eq!(
        pg.null_safe_equals("A1.k", &["A0.k".into()], Some("date")).unwrap(),
        "COALESCE(A1.k, '1970-01-01'::DATE) = COALESCE(A0.k, '1970-01-01'::DATE) AND (A1.k IS NULL) = (A0.k IS NULL)"
    );
    assert_eq!(pg.order_by_nulls("sum(x)", "desc", false).unwrap(), "sum(x) desc NULLS LAST");

    // SQL Server: CASE boolean flag + BIT sentinel + CASE NULLS LAST emulation
    let mssql = dialects.get("sqlserver").unwrap();
    assert_eq!(
        mssql.null_safe_equals("A1.k", &["A0.k".into()], Some("boolean")).unwrap(),
        "COALESCE(A1.k, CAST(0 AS BIT)) = COALESCE(A0.k, CAST(0 AS BIT)) AND CASE WHEN A1.k IS NULL THEN 1 ELSE 0 END = CASE WHEN A0.k IS NULL THEN 1 ELSE 0 END"
    );
    assert_eq!(
        mssql.order_by_nulls("sum(x)", "desc", false).unwrap(),
        "CASE WHEN sum(x) IS NULL THEN 1 ELSE 0 END, sum(x) desc"
    );

    // MySQL: CHAR text cast + CASE NULLS FIRST emulation
    let mysql = dialects.get("mysql").unwrap();
    assert_eq!(
        mysql.null_safe_equals("A1.k", &["A0.k".into()], None).unwrap(),
        "COALESCE(CAST(A1.k AS CHAR), '') = COALESCE(CAST(A0.k AS CHAR), '') AND (A1.k IS NULL) = (A0.k IS NULL)"
    );
    assert_eq!(
        mysql.order_by_nulls("sum(x)", "asc", true).unwrap(),
        "CASE WHEN sum(x) IS NULL THEN 0 ELSE 1 END, sum(x) asc"
    );

    // BigQuery: typed DATE sentinel; CAST AS STRING fallback for date_time
    let bq = dialects.get("bigquery").unwrap();
    assert_eq!(
        bq.null_safe_equals("A1.k", &["A0.k".into()], Some("date")).unwrap(),
        "COALESCE(A1.k, DATE '1970-01-01') = COALESCE(A0.k, DATE '1970-01-01') AND (A1.k IS NULL) = (A0.k IS NULL)"
    );
    assert_eq!(
        bq.null_safe_equals("A1.k", &["A0.k".into()], Some("date_time")).unwrap(),
        "COALESCE(CAST(A1.k AS STRING), '') = COALESCE(CAST(A0.k AS STRING), '') AND (A1.k IS NULL) = (A0.k IS NULL)"
    );
}

#[test]
fn clickhouse_extra_aggregate_and_parametric_call_classify_as_measure() {
    let dir = std::env::temp_dir().join(format!("zsql-ch-agg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: CH\nuid: ch\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "ch:\n  name: CH\n  adapter: clickhouse\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.events.yml"),
        r#"name: Events
physical_name: events
datasource: ch
cost: 100
fields:
  - type: dimension
    name: User ID
    data_type: string
    expression: user_id
  - type: dimension
    name: Latency
    data_type: decimal
    expression: latency_ms
"#,
    )
    .unwrap();
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let model = SemanticModel::build(loaded.snapshot).unwrap();
    let base = dialects.base().unwrap();
    let spec = zsql_spec::Spec::from_value(serde_json::json!({
        "projections": [
            {"calculation": true, "alias": "Uniq Users", "sql": "uniqExact([User ID]@d)"},
            {"calculation": true, "alias": "P95 Latency", "sql": "quantile(0.95)([Latency]@d)"}
        ]
    }))
    .unwrap();
    let q = zsql_spec::lower(&spec, &model, &base).unwrap();
    assert_eq!(q.projections[0].calculation_field_type.as_deref(), Some("measure"));
    assert_eq!(q.projections[1].calculation_field_type.as_deref(), Some("measure"));
}
