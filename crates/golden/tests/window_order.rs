//! A rank over an unordered window ranks every row the same, so a rank
//! function with no explicit order takes the measure it decorates. The
//! functions that keep the expression as their argument take the date.

use zsql_golden::Fixtures;

fn sql_for(fx: &Fixtures, universe_id: &str, line: &str) -> String {
    let semantic = fx.semantic(universe_id).unwrap();
    let (spec, _) = zsql_shorthand::parse_line(line).expect("the line parses");
    let base = fx.dialects().base().unwrap();
    let query = zsql_spec::lower(&zsql_spec::Spec::from_value(spec).unwrap(), &semantic, &base).expect("resolves");
    zsql_planner::Planner::new(&semantic, fx.dialects(), None).plan_query(query, None).expect("plans").sql
}

#[test]
fn a_rank_with_no_order_ranks_by_what_it_decorates() {
    let fx = Fixtures::open(Fixtures::default_root());
    let cases = fx.cases().unwrap();
    // By its whole id: two cases share that prefix, with different universes.
    let base_case = cases
        .values()
        .flatten()
        .find(|c| c.id == "BasketPairTest#test_dedupe_lt_keeps_one_canonical_ordering_per_pair#1")
        .expect("the basket-pair case");

    let sql = sql_for(&fx, &base_case.universe, "Product Name, rank(Web Net Paid)");
    let line = sql.lines().find(|l| l.to_uppercase().contains("RANK()")).unwrap_or_else(|| panic!("a rank column: {sql}"));
    assert!(!line.contains("OVER ()"), "the window is ordered: {line}");
    assert!(line.to_uppercase().contains("ORDER BY"), "by the decorated measure, descending: {line}");
    assert!(line.to_lowercase().contains("desc"), "descending: {line}");
}

#[test]
fn an_explicit_order_still_wins() {
    let fx = Fixtures::open(Fixtures::default_root());
    let cases = fx.cases().unwrap();
    // By its whole id: two cases share that prefix, with different universes.
    let base_case = cases
        .values()
        .flatten()
        .find(|c| c.id == "BasketPairTest#test_dedupe_lt_keeps_one_canonical_ordering_per_pair#1")
        .expect("the basket-pair case");

    let sql = sql_for(&fx, &base_case.universe, "Product Name, rank(Web Net Paid order by Product Name asc)");
    let line = sql.lines().find(|l| l.to_uppercase().contains("RANK()")).unwrap_or_else(|| panic!("a rank column: {sql}"));
    assert!(line.to_lowercase().contains("asc"), "the author's own order: {line}");
    assert!(!line.to_lowercase().contains("desc"), "and not the default: {line}");
}

/// `last_value` is the trap in the rank family's neighbourhood: an ORDER BY
/// with no frame means "up to this row", so the function answers with the
/// row it is on. Where the order is ours, the frame has to be ours too.
#[test]
fn last_value_gets_the_frame_it_needs_when_the_order_is_ours() {
    let fx = Fixtures::open(Fixtures::default_root());
    let cases = fx.cases().unwrap();
    let base_case = cases
        .values()
        .flatten()
        .find(|c| c.id == "BasketPairTest#test_dedupe_lt_keeps_one_canonical_ordering_per_pair#1")
        .expect("the basket-pair case");

    let sql = sql_for(&fx, &base_case.universe, "Product Name, last_value(Web Net Paid)");
    let line = sql.lines().find(|l| l.to_lowercase().contains("last_value")).unwrap_or_else(|| panic!("a last_value column: {sql}"));
    assert!(line.to_uppercase().contains("ORDER BY"), "ordered: {line}");
    assert!(
        line.to_uppercase().contains("UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING"),
        "over the whole partition, or it answers with the current row: {line}"
    );

    // A rank needs no frame: the default one is what ranking means.
    let sql = sql_for(&fx, &base_case.universe, "Product Name, rank(Web Net Paid)");
    let line = sql.lines().find(|l| l.to_uppercase().contains("RANK()")).unwrap();
    assert!(!line.to_uppercase().contains("UNBOUNDED"), "no frame on a rank: {line}");
}

/// The universe of a golden case that truncates `Date` to a month, on the
/// adapter named: `date`, `category` and `Web Net Paid` are in it.
fn month_universe(fx: &Fixtures, adapter: &str) -> zsql_semantic::SemanticModel {
    let case = fx
        .cases()
        .unwrap()
        .into_values()
        .flatten()
        .find(|c| {
            c.id == "CalculatedQueriesTest#test_a_dimension_calculation_over_a_projected_date_is_computed_in_each_child_on_the_field#1"
        })
        .expect("the month-of-date case");
    let mut snapshot = fx.snapshot(&case.universe).unwrap();
    for ds in &mut snapshot.datasources {
        ds.adapter = adapter.into();
    }
    zsql_semantic::SemanticModel::build(snapshot).unwrap()
}

/// Month of date, category, and the window given on Web Net Paid.
fn window_by_month(fx: &Fixtures, adapter: &str, window: serde_json::Value) -> String {
    let semantic = month_universe(fx, adapter);
    let spec = serde_json::json!({"projections": [
        {"field": "date", "decorators": [{"type": "truncate", "grain": "month"}]},
        {"field": "category"},
        {"field": "Web Net Paid", "decorators": [window]},
    ]});
    let base = fx.dialects().base().unwrap();
    let query = zsql_spec::lower(&zsql_spec::Spec::from_value(spec).unwrap(), &semantic, &base).expect("resolves");
    zsql_planner::Planner::new(&semantic, fx.dialects(), None).plan_query(query, None).expect("plans").sql
}

fn over_line(sql: &str) -> String {
    sql.lines().find(|l| l.contains(" OVER (")).unwrap_or_else(|| panic!("a window column: {sql}")).trim().to_string()
}

/// A rank with a date in the query still ranks the value. The window
/// default `{"-1": "asc"}` would order it by the month, and every
/// category in a month would tie.
#[test]
fn a_rank_beside_a_date_ranks_the_value_not_the_date() {
    let fx = Fixtures::open(Fixtures::default_root());
    let line = over_line(&window_by_month(&fx, "postgres", serde_json::json!({"type": "window", "mode": "running", "function": "rank"})));
    assert!(line.contains("ORDER BY sum("), "by the measure: {line}");
    assert!(line.contains(") desc)"), "descending: {line}");
    assert!(!line.to_uppercase().contains("DATE_TRUNC"), "not by the month: {line}");

    // Asked for in so many words, the date order stays.
    let line = over_line(&window_by_month(
        &fx,
        "postgres",
        serde_json::json!({"type": "window", "mode": "running", "function": "rank", "order_by": {"-1": "asc"}}),
    ));
    assert!(line.to_uppercase().contains("ORDER BY DATE_TRUNC"), "by the month, as written: {line}");

    // A running sum keeps the date it runs along.
    let line = over_line(&window_by_month(&fx, "postgres", serde_json::json!({"type": "window", "mode": "running", "function": "sum"})));
    assert!(line.to_uppercase().contains("ORDER BY DATE_TRUNC"), "along the month: {line}");
}

/// BigQuery refuses a window ordered or partitioned by an expression the
/// query groups by ("Window ORDER BY expression references T1.d_date which
/// is neither grouped nor aggregated"), but takes an aggregate of it.
#[test]
fn bigquery_windows_order_and_partition_by_an_aggregate_of_the_grouped_term() {
    let fx = Fixtures::open(Fixtures::default_root());
    let sql = window_by_month(
        &fx,
        "bigquery",
        serde_json::json!({"type": "window", "mode": "running", "function": "sum", "partition_refs": ["category"]}),
    );
    let line = over_line(&sql);
    assert!(line.contains("PARTITION BY max("), "{line}");
    assert!(line.contains("ORDER BY max(CAST(DATE_TRUNC("), "{line}");
    let group_by = sql.split("GROUP BY").nth(1).unwrap_or_else(|| panic!("a grouped query: {sql}"));
    assert!(group_by.contains("DATE_TRUNC("), "the month itself is grouped: {sql}");

    // Elsewhere the term is written as it is grouped.
    let line = over_line(&window_by_month(
        &fx,
        "postgres",
        serde_json::json!({"type": "window", "mode": "running", "function": "sum", "partition_refs": ["category"]}),
    ));
    assert!(!line.contains("max("), "{line}");
}
