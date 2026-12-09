//! A valid join tree plans whatever order its joins come in (#94).
//!
//! The FROM walk takes the joins most expensive first, a join whose left
//! side is not yet placed going to the back. It used to count those
//! misses over the whole walk, so with every cost equal (the order then
//! alphabetical, leaves before the trunk) a two-branch tree ran out of
//! tries after placing a join, and failed "Exhausted join tree. Missing
//! link." A walk now fails only after a full pass places nothing.

use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;

/// Recontact -1:1 right-> Contact -m:1-> Agent History -m:1-> Supervisor
/// and Manager, two roles over one physical table.
fn semantic(name: &str, costs: [u32; 5]) -> (SemanticModel, Dialects) {
    let dir = std::env::temp_dir().join(format!("zsql-join-ties-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: T\nuid: t\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "wh:\n  name: W\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/rel.yml"),
        r#"datasource: wh
recontact_contact:
  left: Recontact Fact
  right: Contact Fact
  sql: "left.contact_code = right.contact_code"
  cardinality: one_to_one
  join: right
contact_agent_history:
  left: Contact Fact
  right: Agent History
  sql: "left.agent_user_id = right.agent_user_id"
  cardinality: many_to_one
  join: left
agent_history_supervisor:
  left: Agent History
  right: Supervisor Dim
  sql: "left.supervisor_user_id = right.agent_user_id"
  cardinality: many_to_one
  join: left
agent_history_manager:
  left: Agent History
  right: Manager Dim
  sql: "left.manager_user_id = right.agent_user_id"
  cardinality: many_to_one
  join: left
"#,
    )
    .unwrap();
    let tables = [
        ("recontact", "Recontact Fact", "repro_recontact", "- {type: dimension, name: Contact Code, data_type: string, expression: contact_code}\n  - {type: measure, name: Recontacts, data_type: integer, expression: sum(has_recontact_cnt)}"),
        ("contact", "Contact Fact", "repro_contact", "- {type: dimension, name: Contact Code, data_type: string, expression: contact_code}\n  - {type: measure, name: Answered, data_type: integer, expression: sum(answered_cnt)}"),
        ("agent", "Agent History", "repro_agent_hist", "- {type: dimension, name: Supervisor User ID, data_type: string, expression: supervisor_user_id}"),
        ("supervisor", "Supervisor Dim", "repro_agent", "- {type: dimension, name: Supervisor, data_type: string, expression: first_name}"),
        ("manager", "Manager Dim", "repro_agent", "- {type: dimension, name: Manager, data_type: string, expression: last_name}"),
    ];
    for ((file, table, physical, fields), cost) in tables.into_iter().zip(costs) {
        std::fs::write(
            dir.join(format!("models/tbl.{file}.yml")),
            format!("name: {table}\nphysical_name: {physical}\ndatasource: wh\ncost: {cost}\nfields:\n  {fields}\n"),
        )
        .unwrap();
    }
    let dialects = Dialects::builtin();
    let loaded = zsql_project::load(&dir, &dialects).expect("loads");
    let _ = std::fs::remove_dir_all(&dir);
    (SemanticModel::build(loaded.snapshot).expect("universe"), dialects)
}

fn plan(name: &str, costs: [u32; 5], fields: &[&str]) -> Result<String, String> {
    let (semantic, dialects) = semantic(name, costs);
    let projections: Vec<_> = fields.iter().map(|f| serde_json::json!({ "field": f })).collect();
    let spec = zsql_spec::Spec::from_value(serde_json::json!({ "projections": projections })).map_err(|e| e.to_string())?;
    let base = dialects.base().map_err(|e| e.to_string())?;
    let q = zsql_spec::lower(&spec, &semantic, &base).map_err(|e| e.to_string())?;
    zsql_planner::Planner::new(&semantic, &dialects, None).plan_query(q, None).map(|p| p.sql).map_err(|e| e.to_string())
}

#[test]
fn equal_costs_plan_both_branches() {
    let sql = plan("equal", [10; 5], &["Supervisor", "Manager", "Recontacts"]).expect("plans with every cost equal");
    for table in ["repro_recontact", "repro_contact", "repro_agent_hist"] {
        assert_eq!(sql.matches(table).count(), 1, "{table} once:\n{sql}");
    }
    assert_eq!(sql.matches("JOIN repro_agent ").count(), 2, "both roles:\n{sql}");
    // Each join comes after the table its left side names.
    let at = |s: &str| sql.find(s).unwrap_or_else(|| panic!("{s} in\n{sql}"));
    assert!(at("repro_recontact") < at("JOIN repro_contact"));
    assert!(at("JOIN repro_contact") < at("JOIN repro_agent_hist"));
    assert!(at("JOIN repro_agent_hist") < at("JOIN repro_agent "));
}

#[test]
fn every_cost_order_plans() {
    // The walk's order follows the costs; none of them may matter.
    for costs in [
        [10, 10, 10, 10, 10],
        [100, 10, 10, 10, 10],
        [10, 100, 10, 10, 10],
        [10, 10, 5, 10, 10],
        [10, 10, 10, 5, 5],
        [1, 2, 3, 4, 5],
        [5, 4, 3, 2, 1],
    ] {
        plan(&format!("costs-{}", costs.map(|c| c.to_string()).join("-")), costs, &["Supervisor", "Manager", "Recontacts"])
            .unwrap_or_else(|e| panic!("costs {costs:?}: {e}"));
    }
}
