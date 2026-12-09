//! A field inlined into another field's formula keeps its own precedence
//! (#93). `[Gross] / [Baskets]` over `Gross = [Sales] + [Discount]` once
//! planned `sum(sales) + sum(disc) / count(...)`: the referenced SQL went
//! in bare, and the division took only its last term.

use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

fn semantic(name: &str) -> (SemanticModel, Dialects) {
    // A directory per caller: these tests run in parallel.
    let dir = std::env::temp_dir().join(format!("zsql-inlined-refs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: T\nuid: t\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "wh:\n  name: W\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.t.yml"),
        r#"name: T
physical_name: sales
datasource: wh
cost: 100
fields:
  - type: dimension
    name: "Id"
    data_type: integer
    expression: {sql: id, primary_key: true}
  - type: measure
    name: "Sales"
    data_type: decimal
    expression: {sql: "sum(sales)"}
  - type: measure
    name: "Discount"
    data_type: decimal
    expression: {sql: "sum(disc)"}
  - type: measure
    name: "Baskets"
    data_type: integer
    expression: {sql: "count(distinct basket)"}
  - type: measure
    name: "Gross"
    data_type: decimal
    expression: {sql: "[Sales]@m + [Discount]@m"}
  - type: measure
    name: "Per Basket"
    data_type: decimal
    expression: {sql: "[Gross]@m / [Baskets]@m"}
  - type: measure
    name: "Bare Per Basket"
    data_type: decimal
    expression: {sql: "[Gross] / [Baskets]"}
  - type: measure
    name: "Net Share"
    data_type: decimal
    expression: {sql: "[Per Basket]@m * [Gross]@m - [Gross]@m"}
  - type: measure
    name: "Negated"
    data_type: decimal
    expression: {sql: "0 - [Gross]@m"}
  - type: measure
    name: "Same Gross"
    data_type: decimal
    expression: {sql: "[Gross]@m"}
  - type: measure
    name: "Rounded"
    data_type: decimal
    expression: {sql: "round([Sales]@m, 2) * [Baskets]@m"}
  - type: dimension
    name: "Total"
    data_type: decimal
    expression: {sql: "sales + disc"}
  - type: dimension
    name: "Ratio"
    data_type: decimal
    expression: {sql: "[Total]@d / qty"}
  - type: dimension
    name: "Label"
    data_type: string
    expression: {sql: "concat(code, ' ) + ')"}
  - type: dimension
    name: "Flag"
    data_type: boolean
    expression: {sql: "is_a or is_b"}
  - type: dimension
    name: "Not A"
    data_type: boolean
    expression: {sql: "NOT(is_a)"}
  - type: dimension
    name: "Not A Is B"
    data_type: boolean
    expression: {sql: "[Not A]@d = is_b"}
  - type: dimension
    name: "Even"
    data_type: boolean
    expression: {sql: "sales = disc"}
  - type: dimension
    name: "Distinct Code"
    data_type: string
    expression: {sql: "distinct code"}
  - type: measure
    name: "Codes"
    data_type: integer
    expression: {sql: "count([Distinct Code]@d)"}
  - type: dimension
    name: "Labelled"
    data_type: string
    expression: {sql: "[Label]@d || name"}
"#,
    )
    .unwrap();
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).expect("loads");
    let _ = std::fs::remove_dir_all(&dir);
    (SemanticModel::build(loaded.snapshot).expect("universe"), dialects)
}

fn plan(name: &str, spec: serde_json::Value) -> String {
    let (semantic, dialects) = semantic(name);
    let spec = zsql_spec::Spec::from_value(spec).expect("spec");
    let base = dialects.base().expect("base");
    let q = zsql_spec::lower(&spec, &semantic, &base).expect("lowers");
    zsql_planner::Planner::new(&semantic, &dialects, None).plan_query(q, None).expect("plans").sql
}

fn select_of(name: &str, fields: &[&str]) -> String {
    let projections: Vec<_> = fields.iter().map(|f| serde_json::json!({ "field": f })).collect();
    plan(name, serde_json::json!({ "projections": projections }))
}

#[test]
fn a_compound_measure_divided_keeps_its_sum_together() {
    let sql = select_of("per-basket", &["Per Basket"]);
    assert!(
        sql.contains(r#"(sum(T0."sales") + sum(T0."disc")) / count(distinct T0."basket")"#),
        "the division takes the whole sum:\n{sql}"
    );
}

#[test]
fn a_bare_reference_is_wrapped_the_same() {
    let sql = select_of("bare", &["Bare Per Basket"]);
    assert!(sql.contains(r#"(sum(T0."sales") + sum(T0."disc")) / count(distinct T0."basket")"#), "{sql}");
}

#[test]
fn nested_references_wrap_at_every_level() {
    let sql = select_of("nested", &["Net Share"]);
    let gross = r#"(sum(T0."sales") + sum(T0."disc"))"#;
    let per_basket = format!(r#"({gross} / count(distinct T0."basket"))"#);
    assert!(sql.contains(&format!("{per_basket} * {gross} - {gross}")), "{sql}");
}

#[test]
fn a_subtracted_reference_is_subtracted_whole() {
    let sql = select_of("negated", &["Negated"]);
    assert!(sql.contains(r#"0 - (sum(T0."sales") + sum(T0."disc"))"#), "{sql}");
}

#[test]
fn a_reference_that_is_the_whole_formula_stays_bare() {
    let sql = select_of("same", &["Same Gross"]);
    assert!(sql.contains(r#"sum(T0."sales") + sum(T0."disc") AS "Same Gross""#), "{sql}");
}

#[test]
fn single_terms_are_not_wrapped() {
    // What every plan before #93 already had right keeps its text.
    let sql = select_of("single", &["Rounded"]);
    assert!(sql.contains(r#"round(sum(T0."sales"), 2) * count(distinct T0."basket")"#), "{sql}");
}

#[test]
fn a_compound_dimension_is_wrapped_in_select_and_group_by() {
    let sql = select_of("dimension", &["Ratio", "Sales"]);
    assert_eq!(sql.matches(r#"(T0."sales" + T0."disc") / T0."qty""#).count(), 2, "SELECT and GROUP BY:\n{sql}");
}

#[test]
fn a_call_with_a_parenthesis_and_an_operator_in_a_string_is_one_term() {
    let sql = select_of("string", &["Labelled", "Sales"]);
    assert!(sql.contains(r#"concat(T0."code", ' ) + ') || T0."name""#), "{sql}");
}

#[test]
fn a_calculation_over_a_compound_calculation_keeps_it_together() {
    let sql = plan(
        "calc",
        serde_json::json!({
            "projections": [{ "field": "Sales" }, { "field": "Discount" }],
            "calculations": [
                { "alias": "A", "sql": "[Sales] + [Discount]", "data_type": "decimal" },
                { "alias": "B", "sql": "[A] * 2", "data_type": "decimal" }
            ]
        }),
    );
    let b = sql.lines().find(|l| l.contains(r#"AS "B""#)).unwrap().trim();
    let a = sql.lines().find(|l| l.contains(r#"AS "A""#)).unwrap().trim();
    let a_sql = a.strip_suffix(r#" AS "A","#).or_else(|| a.strip_suffix(r#" AS "A""#)).unwrap();
    assert_eq!(b.trim_end_matches(','), format!(r#"({a_sql}) * 2 AS "B""#), "B multiplies the whole of A:\n{sql}");
}

#[test]
fn not_before_a_parenthesis_is_an_operator_not_a_call() {
    // `NOT(a) = b` reads `NOT (a = b)`.
    let sql = select_of("not", &["Not A Is B", "Sales"]);
    assert!(sql.contains(r#"(NOT(T0."is_a")) = T0."is_b""#), "{sql}");
}

#[test]
fn a_fragment_as_a_lone_argument_still_reads() {
    let sql = select_of("distinct", &["Codes"]);
    assert!(sql.contains(r#"count(distinct T0."code")"#), "{sql}");
}

fn filtered(name: &str, field: &str, predicate: &str, value: Option<&str>) -> String {
    let mut f = serde_json::json!({ "field": field, "predicate": predicate });
    if let Some(v) = value {
        f["value"] = serde_json::json!(v);
    }
    plan(name, serde_json::json!({ "projections": [{ "field": "Sales" }], "filters": [f] }))
}

#[test]
fn a_filter_on_a_disjunction_compares_all_of_it() {
    let sql = filtered("filter-or", "Flag", "equals", Some("true"));
    assert!(sql.contains(r#"(T0."is_a" or T0."is_b") = "#), "{sql}");
}

#[test]
fn a_null_test_on_a_comparison_tests_all_of_it() {
    let sql = filtered("filter-null", "Even", "is_not_null", None);
    assert!(sql.contains(r#"(T0."sales" = T0."disc") IS NOT NULL"#), "{sql}");
}

#[test]
fn a_filter_on_arithmetic_stays_as_it_was() {
    // Arithmetic binds tighter than any predicate: no parentheses, and the
    // SQL every earlier plan had.
    let sql = filtered("filter-sum", "Total", "greater_than", Some("5"));
    assert!(sql.contains(r#"T0."sales" + T0."disc" > 5"#), "{sql}");
}
