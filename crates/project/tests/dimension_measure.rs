//! A calculation that aggregates only dimensions, as
//! `count(distinct [Customer ID]@d)` does, is a measure: one aggregation
//! computes it over base rows, and the dimensions it reads never join the
//! grain of the nodes beside it.

use std::path::PathBuf;
use std::sync::OnceLock;
use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

fn semantic() -> &'static SemanticModel {
    static MODEL: OnceLock<SemanticModel> = OnceLock::new();
    MODEL.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects/tpcds");
        let loaded = zsql_project::load(&dir, &Dialects::builtin()).unwrap();
        SemanticModel::build(loaded.snapshot).unwrap()
    })
}

fn plan(spec: serde_json::Value) -> Result<String, String> {
    let dialects = Dialects::builtin();
    let spec = zsql_spec::Spec::from_value(spec).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    let query = zsql_spec::lower(&spec, semantic(), &base).map_err(|e| e.to_string())?;
    let planner = zsql_planner::Planner::new(semantic(), &dialects, None);
    planner.plan_query(query, None).map(|p| p.sql).map_err(|e| e.to_string())
}

fn customers() -> serde_json::Value {
    serde_json::json!({"calculation": true, "alias": "Customers", "sql": "count(distinct [Customer ID]@d)", "data_type": "integer"})
}

fn catalog_buyers(apply_to: &[&str]) -> serde_json::Value {
    let mut s = serde_json::json!({
        "keys": ["customer id"],
        "filters": [{"field": "catalog net paid", "predicate": "greater_than", "value": 0}]
    });
    if !apply_to.is_empty() {
        s["apply_to"] = serde_json::json!(apply_to);
    }
    s
}

/// The CTE bodies and the final select, split on the CTE boundaries.
fn parts(sql: &str) -> Vec<&str> {
    sql.split("\n), ").flat_map(|p| p.split("\n)\nSELECT")).collect()
}

fn part_with<'s>(sql: &'s str, needle: &str) -> &'s str {
    let found: Vec<&str> = parts(sql).into_iter().filter(|p| p.contains(needle) && p.contains("FROM\n\tstore_sales")).collect();
    assert_eq!(found.len(), 1, "one store_sales node holds {needle}:\n{sql}");
    found[0]
}

#[test]
fn a_dimension_measure_beside_a_measure_filter_keeps_every_node_at_the_query_grain() {
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, {"field": "store quantity"}, customers()],
        "filters": [{"field": "catalog net paid", "predicate": "greater_than", "value": 0}]
    }))
    .unwrap();
    // The measures are sums, read as they are: nothing is grouped by the
    // customer and nothing takes a max over per-customer rows.
    assert!(!sql.contains("GROUP BY"), "{sql}");
    assert!(!sql.contains("max("), "{sql}");
    let store = part_with(&sql, "count(distinct");
    assert!(store.contains("sum(T0.\"ss_net_paid\")") && store.contains("sum(T0.\"ss_quantity\")"), "{sql}");
    // The filter still tests the catalog total, in its own ungrouped node.
    assert!(sql.contains("FROM\n\tcatalog_sales T0\nHAVING\n\tsum(T0.\"cs_net_paid\") > 0"), "{sql}");
}

#[test]
fn a_segment_on_one_measure_leaves_the_dimension_measure_beside_it_alone() {
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, {"field": "store quantity"}, customers()],
        "segments": [catalog_buyers(&["store net paid"])]
    }))
    .unwrap();
    let plain = part_with(&sql, "count(distinct");
    assert!(plain.contains("sum(T0.\"ss_quantity\")") && !plain.contains("JOIN seg"), "{sql}");
    let segmented = part_with(&sql, "sum(T0.\"ss_net_paid\")");
    assert!(segmented.contains("JOIN seg") && !segmented.contains("count(distinct"), "{sql}");
}

#[test]
fn a_dimension_measure_forks_from_a_segmented_sibling_when_it_is_the_only_plain_member() {
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, customers()],
        "segments": [catalog_buyers(&["store net paid"])]
    }))
    .unwrap();
    assert!(!part_with(&sql, "count(distinct").contains("JOIN seg"), "{sql}");
    assert!(part_with(&sql, "sum(T0.\"ss_net_paid\")").contains("JOIN seg"), "{sql}");
}

#[test]
fn a_segment_applies_to_a_dimension_measure_by_its_alias() {
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, customers()],
        "segments": [catalog_buyers(&["Customers"])]
    }))
    .unwrap();
    assert!(part_with(&sql, "count(distinct").contains("JOIN seg"), "{sql}");
    assert!(!part_with(&sql, "sum(T0.\"ss_net_paid\")").contains("JOIN seg"), "{sql}");
}

#[test]
fn a_multi_fact_ratio_keeps_hosted_dimension_measure_unwrapped_without_grouping_merge() {
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "item category"},
            {"field": "store net paid"},
            {"field": "catalog net paid"},
            customers(),
            {"calculation": true, "alias": "Ratio", "sql": "sum([Store Net Paid]@m) / sum([Catalog Net Paid]@m)"}
        ]
    }))
    .unwrap();
    // One node counts the customers, grouped by the category alone; identity
    // `sum([M])` collapses so the merge is non-grouping with zero `max(...)` hacks.
    assert_eq!(sql.matches("count(distinct").count(), 1, "{sql}");
    assert!(!sql.contains("c_customer_id\" AS"), "the customer is never a column:\n{sql}");
    let merge = sql.rsplit("\n)\nSELECT").next().unwrap();
    assert!(!merge.contains("max("), "no max() hack on root merge:\n{sql}");
    assert!(!merge.contains("GROUP BY"), "no GROUP BY on root merge:\n{sql}");
}

#[test]
fn a_query_of_one_universe_still_plans_as_one_select() {
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, {"field": "store quantity"}, customers()]
    }))
    .unwrap();
    assert!(!sql.contains("WITH"), "{sql}");
    assert!(sql.contains("count(distinct T1.\"c_customer_id\") AS \"Customers\""), "{sql}");
}

#[test]
fn a_dimension_measure_alone_aggregates_on_the_table_that_holds_the_dimension() {
    let sql = plan(serde_json::json!({ "projections": [customers()] })).unwrap();
    assert!(sql.contains("count(distinct T0.\"c_customer_id\") AS \"Customers\"\nFROM\n\tcustomer T0"), "{sql}");
}

#[test]
fn a_dimension_measure_no_measure_table_reaches_aggregates_on_a_table_of_its_own() {
    // Inventory cannot reach the customer, so the count comes from the
    // table that can; the two sit side by side.
    let sql = plan(serde_json::json!({
        "projections": [{"field": "inventory quantity on hand"}, customers()]
    }))
    .unwrap();
    assert!(sql.contains("count(distinct T0.\"c_customer_id\")") && sql.contains("FROM\n\tcustomer T0"), "{sql}");
    assert!(sql.contains("sum(T0.\"inv_quantity_on_hand\")"), "{sql}");
}

#[test]
fn a_prior_period_of_a_dimension_measure_aggregates_base_rows_in_a_shifted_node() {
    let mut c = customers();
    c["alias"] = "Customers LY".into();
    c["decorators"] = serde_json::json!([{"type": "temporalize", "transform": "year_over_year"}]);
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "date", "decorators": [{"type": "truncate", "grain": "year"}]},
            {"field": "store net paid"},
            c
        ]
    }))
    .unwrap();
    assert!(!sql.contains("[Customer ID]"), "the formula is never left unresolved:\n{sql}");
    let shifted = parts(&sql).into_iter().find(|p| p.contains("date_add(") && p.contains("FROM\n\tstore_sales")).expect("a shifted node");
    assert!(shifted.contains("count(distinct T1.\"c_customer_id\") AS \"__msrly_"), "{sql}");
}

#[test]
fn a_share_of_a_dimension_measure_divides_by_a_total_aggregated_on_its_own() {
    let mut c = customers();
    c["alias"] = "Customer share".into();
    c["decorators"] = serde_json::json!([{"type": "contribute"}]);
    let sql = plan(serde_json::json!({
        "projections": [{"field": "item category"}, {"field": "store net paid"}, c]
    }))
    .unwrap();
    assert!(!sql.contains("[Customer ID]"), "{sql}");
    assert!(sql.contains("count(distinct T1.\"c_customer_id\") AS \"__msrtotal_"), "{sql}");
    assert!(sql.lines().any(|l| l.contains("__msrtotal_") && l.contains("AS \"Customer share\"")), "{sql}");
}

#[test]
fn a_window_over_a_dimension_measure_runs_over_its_column_at_the_merge() {
    let mut c = customers();
    c["alias"] = "Running customers".into();
    c["decorators"] = serde_json::json!([{"type": "window", "function": "sum", "mode": "running", "order_by": {"item-category": "asc"}}]);
    let sql = plan(serde_json::json!({
        "projections": [{"field": "item category"}, {"field": "store net paid"}, {"field": "catalog net paid"}, c]
    }))
    .unwrap();
    assert!(!sql.contains("c_customer_id\" AS"), "the customer is never a column:\n{sql}");
    assert_eq!(sql.matches("count(distinct").count(), 1, "{sql}");
    assert!(sql.lines().any(|l| l.contains(" OVER (") && l.contains("AS \"Running customers\"")), "{sql}");
}

#[test]
fn a_cross_fact_entity_count_plans_in_an_isolated_auto_include_cte() {
    // Rule 4c isolates the cross-fact predicate over [Item Category] in its own
    // re-aggregation CTE so sibling measures on the root Merge are never max()-wrapped.
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "item category"},
            {"field": "store net paid"},
            {"field": "catalog net paid"},
            {"calculation": true, "alias": "Actives", "data_type": "integer",
             "sql": "count(distinct case when [Store Net Paid]@m > 0 or [Catalog Net Paid]@m > 0 then [Item Category]@d else null end)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("count(distinct case when"), "{sql}");
    let merge = sql.rsplit("\n)\nSELECT").next().unwrap();
    assert!(!merge.contains("max("), "sibling measures are not max-wrapped:\n{sql}");
    assert!(!merge.contains("GROUP BY"), "root merge is non-grouping:\n{sql}");
}

#[test]
fn a_measure_inside_an_aggregate_over_an_unprojected_dimension_auto_includes_entity_grain() {
    // Rule 4c: measure in predicate with entity dim [Customer ID] in target
    // auto-plans an isolated 2-stage CTE at (query_dims ∪ Customer ID).
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "store net paid"},
            {"calculation": true, "alias": "Big spenders", "data_type": "integer",
             "sql": "count(distinct case when [Store Net Paid]@m > 100 then [Customer ID]@d end)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("GROUP BY\n\tT1.\"c_customer_id\""), "inner CTE groups by Customer ID:\n{sql}");
    assert!(sql.contains("count(distinct case when") || sql.contains("count(distinct CASE WHEN"), "{sql}");
    let root = sql.rsplit("\n)\nSELECT").next().unwrap();
    assert!(!root.contains("max("), "sibling Store Net Paid is not max-wrapped:\n{sql}");
}

#[test]
fn auto_include_also_works_when_measure_is_read_by_its_alias() {
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "store net paid", "alias": "Paid"},
            {"calculation": true, "alias": "Big spenders", "data_type": "integer",
             "sql": "count(distinct case when [Paid] > 100 then [Customer ID]@d end)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("GROUP BY\n\tT1.\"c_customer_id\""), "{sql}");
    assert!(sql.contains("AS \"Big spenders\""), "{sql}");
}

#[test]
fn a_measure_beside_an_aggregate_over_an_unprojected_dimension_decomposes_per_call() {
    // Per-call decomposition lifts `count(distinct [Customer ID]@d)` and
    // collapses `sum([Store Net Paid]@m)` directly in one query.
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "store net paid"},
            {"calculation": true, "alias": "Per customer", "sql": "sum([Store Net Paid]@m) / count(distinct [Customer ID]@d)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("count(distinct T1.\"c_customer_id\")"), "{sql}");
    assert!(sql.contains("AS \"Per customer\""), "{sql}");
    assert!(!sql.contains("GROUP BY"), "{sql}");
}

#[test]
fn a_segment_on_the_dimension_measure_is_the_way_to_count_members_by_a_measure() {
    // Customers whose store total is over 100: the segment totals the
    // measure per customer, the dimension measure counts who is left.
    let sql = plan(serde_json::json!({
        "projections": [{"field": "store net paid"}, customers()],
        "segments": [{
            "keys": ["customer id"],
            "filters": [{"field": "store net paid", "predicate": "greater_than", "value": 100}],
            "apply_to": ["Customers"]
        }]
    }))
    .unwrap();
    assert!(sql.contains("HAVING\n\tsum(T0.\"ss_net_paid\") > 100"), "{sql}");
    assert!(part_with(&sql, "count(distinct").contains("JOIN seg"), "{sql}");
    assert!(!part_with(&sql, "sum(T0.\"ss_net_paid\") AS").contains("JOIN seg"), "{sql}");
}

#[test]
fn a_layer_is_seen_only_through_the_model_it_was_laid_over() {
    let model = semantic();
    let store_sales = model.table_by_uid("store-sales").unwrap();
    let customer_id = model.field_by_name("Customer ID", zsql_semantic::FieldKind::Dimension).unwrap();
    let field: zsql_semantic::Field = serde_json::from_value(
        serde_json::json!({"id": -1, "uid": "synmsr:probe", "name": "synmsr:Probe", "type": "Semantic::Measure", "data_type": "integer"}),
    )
    .unwrap();
    let expression: zsql_semantic::Expression = serde_json::from_value(serde_json::json!({
        "id": -2, "table_id": store_sales.id, "field_id": -1, "sql": "count(distinct [Customer ID])", "dimension_ref_ids": [customer_id.id]
    }))
    .unwrap();
    let before = (model.fields().len(), model.expressions_of(store_sales.id).count());
    let layered = model.layered(vec![field], vec![expression]);

    let measure = zsql_semantic::FieldKind::Measure;
    assert_eq!(layered.field(-1).map(|f| f.name.as_str()), Some("synmsr:Probe"));
    assert!(layered.field_by_uid("synmsr:probe", Some(measure)).is_some());
    assert!(layered.field_by_name("SYNMSR:probe", measure).is_some());
    assert!(layered.expression_for(store_sales.id, -1).is_some());
    assert_eq!(layered.expressions_of(store_sales.id).count(), before.1 + 1);
    // What the model already held is still found through the layer.
    assert_eq!(layered.field(customer_id.id).map(|f| f.id), Some(customer_id.id));
    // The layer is never listed, and the model it was laid over never has it.
    assert_eq!(layered.fields().len(), before.0);
    assert!(model.field(-1).is_none() && model.field_by_uid("synmsr:probe", Some(measure)).is_none());
    assert!(model.expression_for(store_sales.id, -1).is_none());
    assert_eq!((model.fields().len(), model.expressions_of(store_sales.id).count()), before);
}

#[test]
fn a_lifted_plan_leaves_the_model_as_it_was_and_plans_the_same_way_twice() {
    let spec = serde_json::json!({
        "projections": [{"field": "store net paid"}, customers()],
        "filters": [{"field": "catalog net paid", "predicate": "greater_than", "value": 0}]
    });
    let fields = semantic().fields().len();
    let first = plan(spec.clone()).unwrap();
    let second = plan(spec).unwrap();
    assert_eq!(first, second, "node and column names do not depend on the run");
    assert_eq!(semantic().fields().len(), fields);
    assert!(semantic().field_by_name("synmsr:Customers", zsql_semantic::FieldKind::Measure).is_none());
    // And no spec can name a synthetic measure: lowering sees the model alone.
    assert!(plan(serde_json::json!({"projections": [{"field": "synmsr:customers"}]})).is_err());
}

#[test]
fn a_dimension_projected_only_truncated_is_still_aggregated_as_a_measure() {
    // The month of the date is projected, not the date: counting dates at
    // the merge would count the month column, one per row.
    let sql = plan(serde_json::json!({
        "projections": [
            {"field": "date", "decorators": [{"type": "truncate", "grain": "month"}]},
            {"field": "store net paid"},
            {"field": "catalog net paid"},
            {"calculation": true, "alias": "Days", "sql": "count(distinct [Date]@d)", "data_type": "integer"}
        ]
    }))
    .unwrap();
    let hosts: Vec<&str> = parts(&sql).into_iter().filter(|p| p.contains("count(distinct T1.\"d_date\")")).collect();
    assert_eq!(hosts.len(), 1, "one node counts the dates themselves:\n{sql}");
    assert!(hosts[0].contains("GROUP BY\n\tDATE_TRUNC('month'"), "{sql}");
    let merge = sql.rsplit("\n)\nSELECT").next().unwrap();
    assert!(!merge.contains("count(distinct"), "{sql}");
}

#[test]
fn a_measure_inside_an_aggregate_over_a_truncated_dimension_auto_includes_raw_date() {
    let month = serde_json::json!({"field": "date", "decorators": [{"type": "truncate", "grain": "month"}]});
    let sql = plan(serde_json::json!({
        "projections": [
            month.clone(),
            {"field": "store net paid"},
            {"calculation": true, "alias": "Good days", "data_type": "integer",
             "sql": "count(distinct case when [Store Net Paid]@m > 0 then [Date]@d end)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("AS \"Good days\""), "{sql}");
    assert!(sql.contains("T1.\"d_date\""), "inner CTE includes raw Date grain:\n{sql}");

    // Outside an aggregate the reference is the projected column's value.
    let sql = plan(serde_json::json!({
        "projections": [
            month,
            {"field": "store net paid"},
            {"calculation": true, "alias": "Change",
             "sql": "max([Store Net Paid]@m) - lag(max([Store Net Paid]@m), 1) over (order by [Date]@d)"}
        ]
    }))
    .unwrap();
    assert!(sql.contains("AS \"Change\""), "{sql}");
    assert!(sql.contains("max(T0.\"ss_net_paid\")"), "max([Store Net Paid]) pushes down:\n{sql}");
}

/// What explore offers for the spec, as (dimension uids, measure uids).
fn offers(spec: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let dialects = Dialects::builtin();
    let lowered = zsql_spec::lower(&zsql_spec::Spec::from_value(spec.clone()).unwrap(), semantic(), &dialects.base().unwrap()).unwrap();
    let planner = zsql_planner::Planner::new(semantic(), &dialects, None);
    let e = planner.explore(lowered).unwrap();
    (e.dimensions.iter().map(|f| f.uid.clone()).collect(), e.measures.iter().map(|f| f.uid.clone()).collect())
}

#[test]
fn explore_counts_a_dimension_measure_as_a_measure_not_as_grain() {
    let plain = serde_json::json!({"projections": [{"field": "store net paid"}]});
    let with = serde_json::json!({"projections": [{"field": "store net paid"}, customers()]});
    // Beside a measure whose table reaches the customer, the calculation
    // takes nothing away: the customer is not a dimension the other
    // measures must reach.
    assert_eq!(offers(&with), offers(&plain));
    // And a query that plans is not answered with nothing.
    let (dims, measures) = offers(&serde_json::json!({"projections": [{"field": "inventory quantity on hand"}, customers()]}));
    assert!(!dims.is_empty() && !measures.is_empty());
    // A synthetic measure is never offered.
    assert!(!measures.iter().any(|m| m.starts_with("synmsr:")));
}

#[test]
fn what_explore_offers_beside_a_dimension_measure_plans() {
    for base in [
        serde_json::json!([{"field": "store net paid"}, customers()]),
        serde_json::json!([{"field": "inventory quantity on hand"}, customers()]),
        serde_json::json!([customers()]),
    ] {
        let (dims, measures) = offers(&serde_json::json!({ "projections": base }));
        let mut failed = Vec::new();
        for (uid, kind) in dims.iter().map(|d| (d, "@d")).chain(measures.iter().map(|m| (m, "@m"))) {
            let mut projections = base.as_array().unwrap().clone();
            projections.push(serde_json::json!({"field": format!("{uid}{kind}")}));
            if let Err(e) = plan(serde_json::json!({ "projections": projections })) {
                failed.push(format!("{uid}{kind}: {e}"));
            }
        }
        assert!(
            failed.is_empty(),
            "{} of {} offers do not plan beside {base}:\n{}",
            failed.len(),
            dims.len() + measures.len(),
            failed.join("\n")
        );
    }
}
