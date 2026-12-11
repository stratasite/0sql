//! Rails `FinalQueryVisitor`: intermediate nodes become CTEs (or inlined
//! subqueries) around the root statement. When Stage-3 post-window filters
//! (`q.stage3_filters`) are present, wraps the root statement as the final CTE
//! and emits an outer `SELECT ... FROM <root_cte> WHERE ... ORDER BY ...`.

use crate::dag::Graph;
use crate::resolved::ResolvedQuery;
use crate::{Error, Result};

/// The statement, and the offset in it where the root's own statement
/// begins: zero, or past the common table expressions wrapped around it.
/// A caller's row limit applies to that statement and not to a CTE.
pub fn to_sql(graph: &Graph, q: &ResolvedQuery) -> Result<(String, usize)> {
    let root = graph.root();
    let mut intermediates: Vec<(String, String)> = Vec::new();
    for id in graph.post_order() {
        if id == root {
            continue;
        }
        let alias = graph.nodes[id].alias(graph);
        let sql = graph.nodes[id].final_sql(&graph.dialect)?;
        if !intermediates.iter().any(|(a, _)| *a == alias) {
            intermediates.push((alias, sql));
        }
    }
    let last = graph.nodes[root].final_sql(&graph.dialect)?;

    // Stage-3 post-window outer wrapper (§8.1): wrap `root` as a CTE so
    // window-alias filters execute after all window functions across all 13 dialects.
    let final_stmt = if !q.stage3_filters.is_empty() {
        let root_cte = graph.nodes[root].alias(graph);
        if !intermediates.iter().any(|(a, _)| *a == root_cte) {
            intermediates.push((root_cte.clone(), last));
        }
        let select_cols: Vec<String> = graph.nodes[root]
            .projections
            .iter()
            .map(|p| graph.dialect.quote(&p.alias).map_err(Error::from))
            .collect::<Result<Vec<_>>>()?;
        let where_clauses = crate::visitors::sql::render_stage3_where(graph, q)?;
        let order_clauses = crate::visitors::sql::render_stage3_order_by(graph, q)?;
        let mut outer = format!("SELECT\n\t{}\nFROM\n\t{root_cte} __s3", select_cols.join(",\n\t"));
        if !where_clauses.is_empty() {
            outer.push_str(&format!("\nWHERE\n\t{}", where_clauses.join("\n\tAND ")));
        }
        if !order_clauses.is_empty() {
            let parts: Vec<String> = order_clauses.iter().map(|t| format!("\n\t{t}")).collect();
            outer.push_str("\nORDER BY");
            outer.push_str(&parts.join(", "));
        }
        outer
    } else {
        last
    };

    if intermediates.is_empty() {
        return Ok((final_stmt, 0));
    }
    let d = &graph.dialect;
    if d.temp_table_type() == "cte" && d.supports_cte() {
        let mut sql = String::new();
        for (a, inter) in &intermediates {
            if sql.is_empty() {
                sql.push_str(&format!("WITH {a} AS (\n{inter}\n)"));
            } else {
                sql.push_str(&format!(", {a} AS (\n{inter}\n)"));
            }
        }
        sql.push('\n');
        let root_at = sql.len();
        sql.push_str(&final_stmt);
        Ok((sql, root_at))
    } else if d.temp_table_type() == "subquery" && d.supports_sub_queries() {
        // The root statement is the whole string here: splice intermediates in
        // reverse topological order (parents before children) so multi-level
        // nested CTEs (Stage 3, RankFilter, lod: include, Rule 4c) expand completely.
        let mut sql = final_stmt;
        for (a, inter) in intermediates.iter().rev() {
            sql = sql.replace(a, &format!("(\n{inter}\n)"));
        }
        Ok((sql, 0))
    } else {
        Err(Error::Resolution("The datasource doesn't support cross universe joins. Could not produce final SQL query.".into()))
    }
}
