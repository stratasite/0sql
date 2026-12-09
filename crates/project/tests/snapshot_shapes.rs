//! A snapshot measure planned in every shape the decorators and the merge
//! give it, on the TPC-DS fixture's Inventory table (`snapshot: Date`).
//!
//! The snapshot visitor seats a `MAX([Date]@d)` of its own on the query.
//! A merge built after it (one share of a total, with no second measure to
//! have built the merge first) took that along as an output, and the
//! warehouse got `MAX([Date]@d)` as written. The goldens only pair the
//! snapshot measure with a second measure, so none saw it. This sweep
//! plans the shapes around it and refuses any SQL that still carries a
//! model reference.

use std::path::PathBuf;
use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

fn semantic() -> (SemanticModel, Dialects) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).expect("loads");
    (SemanticModel::build(loaded.snapshot).expect("universe"), dialects)
}

fn plan(semantic: &SemanticModel, dialects: &Dialects, spec: serde_json::Value) -> Result<String, String> {
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, semantic, &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(semantic, dialects, None).plan_query(q, None).map(|p| p.sql).map_err(|e| e.to_string())
}

/// A model reference left in planned SQL: `[Name]@d` or `[Name]@m`, in
/// either case, outside a string literal.
fn leftover_reference(sql: &str) -> Option<String> {
    let mut in_string = false;
    let b = sql.as_bytes();
    for (i, c) in b.iter().enumerate() {
        match c {
            b'\'' => in_string = !in_string,
            b']' if !in_string && b.get(i + 1) == Some(&b'@') && matches!(b.get(i + 2), Some(b'd' | b'm' | b'D' | b'M')) => {
                let start = sql[..i].rfind('[').unwrap_or(i);
                return Some(sql[start..(i + 3).min(sql.len())].to_string());
            }
            _ => {}
        }
    }
    None
}

#[test]
fn the_leftover_check_finds_what_it_must() {
    assert_eq!(leftover_reference("SELECT MAX([Date]@d) AS x").as_deref(), Some("[Date]@d"));
    assert_eq!(leftover_reference("SELECT [Net Paid]@M"), Some("[Net Paid]@M".into()));
    assert_eq!(leftover_reference("SELECT '[Date]@d' AS label"), None);
    assert_eq!(leftover_reference("SELECT T0.\"d_date\""), None);
}

const INVENTORY: &str = "Inventory Quantity On Hand";

fn decorated(decorator: Option<serde_json::Value>) -> serde_json::Value {
    let mut p = serde_json::json!({ "field": INVENTORY, "alias": "Inv" });
    if let Some(d) = decorator {
        p["decorators"] = serde_json::json!([d]);
    }
    p
}

#[test]
fn a_share_of_a_snapshot_measure_alone_plans_without_the_snapshot_date() {
    let (semantic, dialects) = semantic();
    let sql = plan(
        &semantic,
        &dialects,
        serde_json::json!({
            "projections": [{ "field": "Item Brand" }, decorated(Some(serde_json::json!({ "type": "contribute" })))]
        }),
    )
    .expect("plans");
    assert_eq!(leftover_reference(&sql), None, "{sql}");
    assert!(!sql.contains("SnapshotJoinDate"), "the snapshot node's own column is no output:\n{sql}");
    let outer = sql.rsplit_once(")\nSELECT").map(|(_, s)| s).unwrap_or(&sql);
    assert_eq!(outer.split("\nFROM").next().unwrap().matches(" AS ").count(), 2, "Item Brand and the share only:\n{outer}");
    // The as-of date still holds both the measure and its total to the
    // latest snapshot.
    assert!(sql.matches("MAX(T1.\"d_date\")").count() >= 1, "{sql}");
    assert!(sql.matches("ON T3.\"d_date\" = A2.").count() + sql.matches("ON T2.\"d_date\" = A1.").count() >= 2, "{sql}");
}

#[test]
fn every_snapshot_shape_plans_to_translated_sql() {
    let (semantic, dialects) = semantic();
    let decorators: Vec<(&str, Option<serde_json::Value>)> = vec![
        ("none", None),
        ("share", Some(serde_json::json!({ "type": "contribute" }))),
        ("share keeping filters", Some(serde_json::json!({ "type": "contribute", "ignore_partition_filters": false }))),
        ("share by brand", Some(serde_json::json!({ "type": "contribute", "partition_refs": ["item-brand"] }))),
        ("moving average", Some(serde_json::json!({ "type": "window", "function": "avg", "mode": "moving", "size": 3, "order_by": {} }))),
        ("month over month", Some(serde_json::json!({ "type": "temporalize", "transform": "month_over_month" }))),
    ];
    let month = serde_json::json!({ "field": "Date", "decorators": [{ "type": "truncate", "grain": "month" }] });
    let dimensions: Vec<(&str, Vec<serde_json::Value>)> = vec![
        ("no dimension", vec![]),
        ("brand", vec![serde_json::json!({ "field": "Item Brand" })]),
        ("month", vec![month.clone()]),
        ("brand and month", vec![serde_json::json!({ "field": "Item Brand" }), month]),
    ];
    let others: Vec<(&str, Vec<serde_json::Value>)> =
        vec![("alone", vec![]), ("beside a sales measure", vec![serde_json::json!({ "field": "Store Net Paid" })])];
    let filters: Vec<(&str, serde_json::Value)> = vec![
        ("unfiltered", serde_json::json!([])),
        ("since 2001", serde_json::json!([{ "field": "Date", "predicate": "greater_than_or_equal_to", "value": "2001-01-01" }])),
    ];

    let (mut planned, mut refused) = (0, Vec::new());
    let mut failures = Vec::new();
    for (dname, decorator) in &decorators {
        for (gname, dims) in &dimensions {
            for (oname, other) in &others {
                for (fname, filter) in &filters {
                    let mut projections = dims.clone();
                    projections.push(decorated(decorator.clone()));
                    projections.extend(other.iter().cloned());
                    let case = format!("{dname}, {gname}, {oname}, {fname}");
                    let spec = serde_json::json!({ "projections": projections, "filters": filter });
                    match plan(&semantic, &dialects, spec) {
                        Ok(sql) => {
                            planned += 1;
                            if let Some(r) = leftover_reference(&sql) {
                                failures.push(format!("{case}: {r} left in\n{sql}"));
                            }
                        }
                        // A time comparison over no date has nothing to
                        // compare; a refusal there is the right answer.
                        Err(e) if *dname == "month over month" && !gname.contains("month") => refused.push(format!("{case}: {e}")),
                        // A share by a dimension the query leaves out is
                        // refused by validation, as it should be.
                        Err(e) if *dname == "share by brand" && !gname.contains("brand") && e.contains("not a projected dimension") => {
                            refused.push(format!("{case}: {e}"))
                        }
                        Err(e) => failures.push(format!("{case}: refused: {e}")),
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} shapes went wrong:\n\n{}",
        failures.len(),
        planned + refused.len() + failures.len(),
        failures.join("\n\n")
    );
    assert!(planned >= 80, "most shapes plan: {planned} did; refused: {refused:#?}");
}
