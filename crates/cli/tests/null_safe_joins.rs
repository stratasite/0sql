//! End-to-end DuckDB execution tests for Phase 0 NULL-safe merges and top_n join-backs.

use duckdb::Connection;
use std::sync::OnceLock;
use zsql_core::{Model, SqlRequest};
use zsql_dialect::Dialects;

fn dialects() -> &'static Dialects {
    static D: OnceLock<Dialects> = OnceLock::new();
    D.get_or_init(Dialects::builtin)
}

fn build_model(name: &str) -> Model {
    let dir = std::env::temp_dir().join(format!("zsql-duck-nullsafe-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: N\nuid: n\nproduction_branch: main\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "duck:\n  name: Duck\n  adapter: duckdb\n  tier: hot\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.a.yml"),
        r#"name: Store
physical_name: store_sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: measure
    name: Store Paid
    data_type: decimal
    expression: sum(amount)
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("models/tbl.b.yml"),
        r#"name: Web
physical_name: web_sales
datasource: duck
cost: 100
fields:
  - type: dimension
    name: Category
    data_type: string
    expression: category
  - type: measure
    name: Web Paid
    data_type: decimal
    expression: sum(amount)
"#,
    )
    .unwrap();
    let loaded = zsql_project::load(&dir, dialects()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Model::from_loaded("n", "main", loaded, dialects()).unwrap()
}

fn plan(model: &Model, spec: serde_json::Value) -> String {
    let req = SqlRequest { spec: Some(spec), expr: None, context: None };
    model.sql(req, &|_| Ok(())).unwrap().sql
}

#[test]
fn null_keys_merge_into_one_row_without_colliding_with_empty_string_sentinel() {
    let model = build_model("merge");
    let sql = plan(
        &model,
        serde_json::json!({
            "projections": [
                {"field": "Category"},
                {"field": "Store Paid"},
                {"field": "Web Paid"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE store_sales (category VARCHAR, amount DOUBLE);
        CREATE TABLE web_sales   (category VARCHAR, amount DOUBLE);
        INSERT INTO store_sales VALUES (NULL, 10.0), ('', 20.0), ('Books', 30.0);
        INSERT INTO web_sales   VALUES (NULL, 100.0), ('', 200.0), ('Music', 300.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let mut rows: Vec<(Option<String>, Option<f64>, Option<f64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(
        rows,
        vec![
            (None, Some(10.0), Some(100.0)),
            (Some("".into()), Some(20.0), Some(200.0)),
            (Some("Books".into()), Some(30.0), None),
            (Some("Music".into()), None, Some(300.0)),
        ],
        "SQL:\n{sql}"
    );
}

#[test]
fn top_n_preserves_null_key_winner_on_join_back() {
    let model = build_model("topn");
    let sql = plan(
        &model,
        serde_json::json!({
            "projections": [
                {"field": "Category"},
                {"field": "Store Paid", "order_by": "desc"}
            ],
            "filters": [
                {"field": "Category", "predicate": "top_n", "value": 2, "top_n_measure": "Store Paid"}
            ]
        }),
    );

    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE store_sales (category VARCHAR, amount DOUBLE);
        INSERT INTO store_sales VALUES (NULL, 500.0), ('', 300.0), ('Books', 100.0);
        "#,
    )
    .unwrap();

    let mut stmt = conn.prepare(&sql).unwrap();
    let rows: Vec<(Option<String>, f64)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();

    assert_eq!(rows, vec![(None, 500.0), (Some("".into()), 300.0)], "SQL:\n{sql}");
}
