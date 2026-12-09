//! Fixes from a review of the #93/#94 branch, each planned end to end.

use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

fn semantic(name: &str, adapter: &str, files: &[(&str, &str)]) -> (SemanticModel, Dialects) {
    let dir = std::env::temp_dir().join(format!("zsql-path-calc-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: T\nuid: t\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), format!("wh:\n  name: W\n  adapter: {adapter}\n  tier: hot\n")).unwrap();
    for (file, text) in files {
        std::fs::write(dir.join("models").join(file), text).unwrap();
    }
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).expect("loads");
    let _ = std::fs::remove_dir_all(&dir);
    (SemanticModel::build(loaded.snapshot).expect("universe"), dialects)
}

fn plan(semantic: &SemanticModel, dialects: &Dialects, spec: serde_json::Value) -> String {
    let spec = zsql_spec::Spec::from_value(spec).expect("spec");
    let base = dialects.base().expect("base");
    let q = zsql_spec::lower(&spec, semantic, &base).expect("lowers");
    zsql_planner::Planner::new(semantic, dialects, None).plan_query(q, None).expect("plans").sql
}

/// SQL Server quotes a column in brackets, as a model names a field. A
/// column put in for one reference was read again as the next.
#[test]
fn a_bracketed_column_is_not_read_as_a_reference() {
    let (semantic, dialects) = semantic(
        "sqlserver",
        "sqlserver",
        &[(
            "tbl.t.yml",
            r#"name: T
physical_name: sales
datasource: wh
cost: 10
fields:
  - {type: dimension, name: sales, data_type: decimal, expression: {sql: sales}}
  - {type: dimension, name: disc, data_type: decimal, expression: {sql: disc}}
  - {type: dimension, name: Amount, data_type: decimal, expression: {sql: "sales + disc"}}
  - {type: dimension, name: Mix, data_type: decimal, expression: {sql: "[Amount]@d * [disc]@d * [sales]@d + qty"}}
  - {type: measure, name: Total, data_type: decimal, expression: {sql: "sum(sales)"}}
"#,
        )],
    );
    let sql = plan(&semantic, &dialects, serde_json::json!({ "projections": [{ "field": "Mix" }, { "field": "Total" }] }));
    assert!(!sql.contains("T0.T0."), "{sql}");
    assert!(sql.contains("(T0.[sales] + T0.[disc]) * T0.[disc] * T0.[sales] + T0.[qty] AS [Mix]"), "{sql}");
}

/// A snapshot date two joins away, the far join the cheaper: the middle
/// table was aliased by the far join and its own join then skipped.
#[test]
fn a_two_hop_path_joins_every_table_in_order() {
    let table = |name: &str, physical: &str, cost: u32, extra: &str, fields: &str| {
        format!("name: {name}\nphysical_name: {physical}\ndatasource: wh\ncost: {cost}\n{extra}fields:\n{fields}\n")
    };
    let files = [
        (
            "rel.yml",
            "datasource: wh\nstock_period:\n  left: Stock\n  right: Period\n  sql: \"left.period_id = right.period_id\"\n  cardinality: many_to_one\n  join: inner\nperiod_day:\n  left: Period\n  right: Day Dim\n  sql: \"left.day_id = right.day_id\"\n  cardinality: many_to_one\n  join: inner\nstock_item:\n  left: Stock\n  right: Item\n  sql: \"left.item_id = right.item_id\"\n  cardinality: many_to_one\n  join: inner\n".to_string(),
        ),
        ("tbl.stock.yml", table("Stock", "stock", 100, "snapshot: Day\n", "  - {type: measure, name: On Hand, data_type: integer, snapshot: ending, expression: {sql: sum(qty)}}")),
        ("tbl.period.yml", table("Period", "period", 10, "", "  - {type: dimension, name: Period Id, data_type: integer, expression: {sql: period_id}}")),
        ("tbl.day.yml", table("Day Dim", "day_dim", 1, "", "  - {type: dimension, name: Day, data_type: date, expression: {sql: d}}")),
        ("tbl.item.yml", table("Item", "item", 1, "", "  - {type: dimension, name: Brand, data_type: string, expression: {sql: brand}}")),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (*f, t.as_str())).collect();
    let (semantic, dialects) = semantic("twohop", "duckdb", &files);
    let sql = plan(&semantic, &dialects, serde_json::json!({ "projections": [{ "field": "Brand" }, { "field": "On Hand" }] }));
    let outer = sql.rsplit_once(")\nSELECT").map(|(_, s)| s).unwrap_or(&sql);
    // Every alias the outer statement names is joined before it is used.
    let at = |s: &str| outer.find(s).unwrap_or_else(|| panic!("{s} in\n{outer}"));
    assert!(at("JOIN period ") < at("JOIN day_dim "), "{outer}");
    let period_alias = outer[at("JOIN period ") + "JOIN period ".len()..].split_whitespace().next().unwrap();
    assert!(outer.contains(&format!("ON {period_alias}.day_id")), "day_dim joins on the period just joined:\n{outer}");
}

/// A share over a calculation that names another by alias: the inner one
/// was left at the current values in the denominator, and every share was 1.
#[test]
fn a_share_of_a_calculation_over_a_calculation_totals_both() {
    let (semantic, dialects) = semantic(
        "calc-share",
        "duckdb",
        &[(
            "tbl.t.yml",
            r#"name: T
physical_name: sales
datasource: wh
cost: 10
fields:
  - {type: dimension, name: Dept, data_type: string, expression: {sql: dept}}
  - {type: measure, name: Sales, data_type: decimal, expression: {sql: "sum(sales)"}}
  - {type: measure, name: Discount, data_type: decimal, expression: {sql: "sum(disc)"}}
"#,
        )],
    );
    let sql = plan(
        &semantic,
        &dialects,
        serde_json::json!({
            "projections": [{ "field": "Dept" }, { "field": "Sales" }, { "field": "Discount" }],
            "calculations": [
                { "alias": "A", "sql": "[Sales] + [Discount]", "data_type": "decimal" },
                { "alias": "B", "sql": "[A] * 2", "data_type": "decimal", "decorators": [{ "type": "contribute" }] }
            ]
        }),
    );
    let b: String = sql.split(r#"AS "A","#).nth(1).and_then(|s| s.split(r#"AS "B""#).next()).unwrap_or_default().to_string();
    let (numerator, denominator) = b.split_once(" / ").unwrap_or_else(|| panic!("a share:\n{sql}"));
    assert!(numerator.contains("A0.") && !numerator.contains("__msrtotal"), "{b}");
    assert_eq!(denominator.matches("__msrtotal").count(), 2, "both of A's measures totalled:\n{b}");
    assert!(!denominator.contains("A0."), "nothing in the total is a current value:\n{b}");
}
