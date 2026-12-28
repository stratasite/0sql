//! A comparison's earlier period counts when a table is chosen by its
//! partitions. Two tables hold the same facts: Contacts (cold, every
//! date) and Contact Metrics (hot, partitioned to the last six months).
//! A date filter inside the hot table's range used to pick it even when
//! the comparison's earlier period lay outside, so that period came back
//! empty with no word. Now a table scores as holding a filter only when
//! it holds every span the comparisons move it to; when the table chosen
//! still misses one, the plan says so in a warning.

use zsql_dialect::Dialects;
use zsql_planner::Plan;
use zsql_semantic::SemanticModel;

fn semantic() -> (SemanticModel, Dialects) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zsql-comparison-partitions-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: T\nuid: t\nproduction_branch: main\n").unwrap();
    std::fs::write(
        dir.join("datasources.yml"),
        "hot_ds:\n  name: Hot\n  adapter: duckdb\n  tier: hot\ncold_ds:\n  name: Cold\n  adapter: duckdb\n  tier: cold\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/tbl.contact_metrics.yml"),
        r#"name: Contact Metrics
physical_name: main.contact_metrics
datasource: hot_ds
cost: 5
partitions:
  - {dimension: Date, predicate: between, filter_value: 6m, filter_value_end: 1d}
fields:
  - {type: dimension, name: Date, data_type: date, expression: {sql: contact_date}}
  - {type: measure, name: Answered, data_type: bigint, expression: {sql: sum(answered)}}
  - {type: measure, name: Escalations, data_type: bigint, expression: {sql: sum(esc)}}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("models/tbl.contacts.yml"),
        r#"name: Contacts
physical_name: main.contacts
datasource: cold_ds
cost: 100
fields:
  - {type: dimension, name: Date, data_type: date, expression: {sql: contact_date}}
  - {type: measure, name: Answered, data_type: bigint, expression: {sql: sum(answered)}}
"#,
    )
    .unwrap();
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).expect("loads");
    let _ = std::fs::remove_dir_all(&dir);
    (SemanticModel::build(loaded.snapshot).expect("universe"), dialects)
}

fn plan(spec: serde_json::Value) -> Plan {
    let (semantic, dialects) = semantic();
    let spec = zsql_spec::Spec::from_value(spec).expect("spec");
    let base = dialects.base().expect("base dialect");
    let q = zsql_spec::lower(&spec, &semantic, &base).expect("lowers");
    let now = zsql_planner::sql::dates::parse_fixed("2026-12-15 12:00:00").unwrap();
    zsql_planner::sql::dates::with_now(now, || zsql_planner::Planner::new(&semantic, &dialects, None).plan_query(q, None)).expect("plans")
}

fn compared(measure: &str, transform: &str, filter: Option<(&str, &str)>, date: bool) -> serde_json::Value {
    let mut projections = vec![
        serde_json::json!({"field": measure}),
        serde_json::json!({"field": measure, "alias": "before", "decorators": [{"type": "temporalize", "transform": transform}]}),
    ];
    if date {
        projections.insert(0, serde_json::json!({"field": "Date", "decorators": [{"type": "truncate", "grain": "month"}]}));
    }
    let mut spec = serde_json::json!({ "projections": projections });
    if let Some((from, to)) = filter {
        spec["filters"] = serde_json::json!([{"field": "Date", "predicate": "between", "value": from, "value_end": to}]);
    }
    spec
}

fn outside(p: &Plan) -> Vec<&zsql_planner::Warning> {
    p.warnings.iter().filter(|w| w.code == "comparison_outside_partition").collect()
}

#[test]
fn year_over_year_plans_on_the_table_that_holds_both_years() {
    let p = plan(compared("Answered", "year_over_year", Some(("0m", "1d")), false));
    assert_eq!(p.datasource, "Cold", "{}", p.sql);
    assert!(outside(&p).is_empty(), "{:?}", p.warnings);
}

#[test]
fn previous_period_plans_on_the_table_that_holds_the_earlier_stretch() {
    let p = plan(compared("Answered", "previous_period", Some(("6m", "1d")), false));
    assert_eq!(p.datasource, "Cold", "{}", p.sql);
    assert!(outside(&p).is_empty(), "{:?}", p.warnings);
}

#[test]
fn an_earlier_period_inside_the_partition_keeps_the_hot_table() {
    let p = plan(compared("Answered", "month_over_month", Some(("0m", "1d")), false));
    assert_eq!(p.datasource, "Hot", "{}", p.sql);
    assert!(outside(&p).is_empty(), "{:?}", p.warnings);
}

#[test]
fn without_a_comparison_the_choice_is_unchanged() {
    let spec = serde_json::json!({
        "projections": [{"field": "Answered"}],
        "filters": [{"field": "Date", "predicate": "between", "value": "0m", "value_end": "1d"}]
    });
    assert_eq!(plan(spec).datasource, "Hot");
    let spec = serde_json::json!({
        "projections": [{"field": "Answered"}],
        "filters": [{"field": "Date", "predicate": "between", "value": "18m", "value_end": "18m"}]
    });
    assert_eq!(plan(spec).datasource, "Cold");
    let p = plan(serde_json::json!({"projections": [{"field": "Answered"}]}));
    assert_eq!(p.datasource, "Hot");
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn a_measure_only_the_partitioned_table_holds_plans_there_and_warns() {
    let p = plan(compared("Escalations", "year_over_year", Some(("0m", "1d")), false));
    assert_eq!(p.datasource, "Hot", "{}", p.sql);
    let w = outside(&p);
    assert_eq!(w.len(), 1, "{:?}", p.warnings);
    assert_eq!(w[0].projection.as_deref(), Some("before"));
    assert!(w[0].field.is_some());
    assert!(w[0].message.contains("Contact Metrics") && w[0].message.contains("between 6m and 1d"), "{}", w[0].message);
}

#[test]
fn with_no_date_filter_hot_still_wins_and_the_comparison_warns() {
    let p = plan(compared("Answered", "year_over_year", None, true));
    assert_eq!(p.datasource, "Hot", "{}", p.sql);
    let w = outside(&p);
    assert_eq!(w.len(), 1, "{:?}", p.warnings);
    assert_eq!(w[0].projection.as_deref(), Some("before"));
    assert!(w[0].message.contains("between 6m and 1d"), "{}", w[0].message);
}
