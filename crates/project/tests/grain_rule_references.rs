//! A measure whose expression names a measure with a grain rule of its
//! own (exclusions, inclusions, a snapshot) reads that measure at its own
//! grain, from its own node. Inlined, the rule was lost: a share of the
//! total over all products read 100% in every row.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

/// A copy of a fixture project with `extra` appended to one model file.
fn model(name: &str, file: &str, extra: &str) -> SemanticModel {
    let from = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects").join(name);
    let dir = std::env::temp_dir().join(format!("zsql-grain-refs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy(&from, &dir);
    let path = dir.join(file);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(extra);
    std::fs::write(&path, text).unwrap();
    let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
    SemanticModel::build(loaded.snapshot).unwrap()
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

const GROCERY_EXTRA: &str = "
  - type: measure
    name: Share Points
    data_type: decimal
    expression:
      sql: \"[Share of Total Spend] * 100\"

  - type: measure
    name: Spend Over Median Basket
    data_type: decimal
    expression:
      sql: \"[Sales Value] / [Median Basket Value]\"
";

fn grocery() -> &'static SemanticModel {
    static MODEL: std::sync::OnceLock<SemanticModel> = std::sync::OnceLock::new();
    MODEL.get_or_init(|| model("grocery-store", "models/transactions/tbl.transactions.yml", GROCERY_EXTRA))
}

fn plan_on(semantic: &SemanticModel, spec: Value) -> String {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).unwrap();
    let base = dialects.base().unwrap();
    let query = zsql_spec::lower(&spec, semantic, &base).unwrap();
    let planner = zsql_planner::Planner::new(semantic, &dialects, None);
    let sql = planner.plan_query(query, None).map(|p| p.sql).unwrap();
    // Nothing is left unread: a reference the planner could not wire
    // stays in the text as written.
    assert!(!sql.contains('['), "an unresolved reference:\n{sql}");
    sql
}

fn by_department(measures: &[&str], filters: Value) -> Value {
    let mut projections = vec![json!({"field": "Department"})];
    projections.extend(measures.iter().map(|m| json!({"field": m})));
    json!({"projections": projections, "filters": filters})
}

/// The final SELECT, after the last CTE.
fn last(sql: &str) -> &str {
    sql.rsplit("\n)\nSELECT").next().unwrap()
}

/// The CTE bodies, each up to its closing parenthesis.
fn ctes(sql: &str) -> Vec<&str> {
    let body = sql.rsplit_once("\n)\nSELECT").map(|(b, _)| b).unwrap_or("");
    body.split("\n), ").collect()
}

/// The CTE that totals sales over every product: no product join, no
/// grouping.
fn all_products(sql: &str) -> &str {
    ctes(sql)
        .into_iter()
        .find(|c| c.contains("sum(T0.\"sales_value\")") && !c.contains("dim_product") && !c.contains("GROUP BY"))
        .unwrap_or_else(|| panic!("no total over all products:\n{sql}"))
}

const SELF_SHARE: &str = "sum(T0.\"sales_value\") / sum(T0.\"sales_value\")";

#[test]
fn a_share_of_an_exclusion_measure_divides_by_its_own_total() {
    let sql = plan_on(grocery(), by_department(&["Share of Total Spend"], json!([])));
    assert!(!sql.contains(SELF_SHARE), "the rule was dropped:\n{sql}");
    all_products(&sql);
    assert!(last(&sql).contains(" / A1.") && last(&sql).contains("CROSS JOIN"), "{sql}");

    // Beside the measures it is built from, the same.
    let sql = plan_on(grocery(), by_department(&["Sales Value", "Total Sales All Products", "Share of Total Spend"], json!([])));
    assert!(!sql.contains(SELF_SHARE), "the rule was dropped:\n{sql}");
    all_products(&sql);
}

#[test]
fn a_filter_the_rule_ignores_stays_out_of_the_denominator() {
    let filter = json!([{"field": "Department", "predicate": "equals", "value": "PRODUCE"}]);
    let sql = plan_on(grocery(), by_department(&["Share of Total Spend"], filter));
    assert!(!all_products(&sql).contains("WHERE"), "Product filters are ignored by the total:\n{sql}");
    let numerator = ctes(&sql).into_iter().find(|c| c.contains("dim_product")).expect("the department's own sales");
    assert!(numerator.contains("WHERE") && numerator.contains("produce"), "{sql}");
}

#[test]
fn a_filter_on_the_share_compares_the_share() {
    let filter = json!([{"field": "Share of Total Spend", "predicate": "greater_than", "value": 0.1}]);
    let sql = plan_on(grocery(), by_department(&[], filter));
    assert!(!sql.contains(SELF_SHARE), "the rule was dropped:\n{sql}");
    all_products(&sql);
    assert!(last(&sql).contains("WHERE") && last(&sql).contains(" / A1."), "{sql}");
}

#[test]
fn a_compound_over_the_share_keeps_the_rule_two_levels_down() {
    let sql = plan_on(grocery(), by_department(&["Share Points"], json!([])));
    assert!(!sql.contains(SELF_SHARE), "the rule was dropped:\n{sql}");
    all_products(&sql);
    assert!(last(&sql).contains("* 100 AS \"Share Points\""), "{sql}");
}

#[test]
fn a_compound_over_an_inclusion_measure_reads_its_roll_up() {
    for measures in [&["Spend Over Median Basket"][..], &["Median Basket Value", "Spend Over Median Basket"]] {
        let sql = plan_on(grocery(), by_department(measures, json!([])));
        assert!(sql.contains("percentile_cont(0.5)"), "{sql}");
        assert!(last(&sql).contains(" / M1."), "the median comes from its roll-up:\n{sql}");
    }
}

#[test]
fn a_compound_over_a_snapshot_measure_reads_the_snapshot() {
    let tpcds = model(
        "tpcds",
        "models/inventory/tbl.inventory.yml",
        "
  - type: measure
    name: Units On Hand Plus One
    data_type: integer
    expression:
      sql: \"[Inventory Quantity On Hand] + 1\"
",
    );
    let spec = |m: &str| json!({"projections": [{"field": "Year"}, {"field": m}]});
    let alone = plan_on(&tpcds, spec("Inventory Quantity On Hand"));
    let compound = plan_on(&tpcds, spec("Units On Hand Plus One"));
    for sql in [&alone, &compound] {
        assert!(sql.contains("MAX(T1.\"d_date\")"), "the snapshot's last date:\n{sql}");
    }
    assert!(last(&compound).contains("+ 1 AS \"Units On Hand Plus One\""), "{compound}");
}
