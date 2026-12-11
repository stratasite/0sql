//! Rails `SqlVisitor`: renders every node to SQL text, inputs first.

use crate::dag::{AliasKey, Entity, Filtered, Graph, Node, NodeId, Projected, RefKey, Reference};
use crate::resolved::{FilledTree, ResolvedQuery};
use crate::sql::dates;
use crate::sql::expr::{as_comparand, qualify, substitute_refs};
use crate::sql::Builder;
use crate::{Error, Result};
use zsql_semantic::{DataType, Expression, Field, Predicate, SemanticModel};
use zsql_spec::DecoratorKind;

pub fn run<'a>(graph: &Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Result<()> {
    for id in graph.post_order() {
        let sql = node_to_sql(graph, semantic, q, id)?;
        *graph.nodes[id].sql.borrow_mut() = Some(sql);
    }
    Ok(())
}

struct Ctx<'g, 'a> {
    graph: &'g Graph<'a>,
    semantic: &'a SemanticModel,
    q: &'g ResolvedQuery<'a>,
}

fn node_to_sql<'a>(graph: &Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>, id: NodeId) -> Result<String> {
    let cx = Ctx { graph, semantic, q };
    let node = &graph.nodes[id];
    if let Some(rf) = &node.rank_filter {
        return render_rank_filter(&cx, node, rf);
    }
    let mut sql = Builder::new();

    {
        let _t = crate::profile::span("sql.from");
        if node.is_merge() {
            for clause in nodes_to_from_clause(&cx, node)? {
                sql.from(clause);
            }
        } else {
            for clause in from_clauses(&cx, node)? {
                sql.from(clause);
            }
        }
    }

    {
        let _t = crate::profile::span("sql.select");
        for p in &node.projections {
            sql.select(projection_to_select_sql(&cx, p, node)?);
        }
    }

    {
        let _t = crate::profile::span("sql.where");
        translate_node_filters_to_sql(&cx, &mut sql, node)?;
        for ew in &node.extra_where {
            let mut pairs: Vec<(String, String)> = Vec::with_capacity(ew.fields.len());
            for f in &ew.fields {
                if let Some(r) = node.field_refs.get(&RefKey::Field(f.id)) {
                    let ref_sql = ref_to_sql_any(&cx, r, node)?;
                    pairs.push((f.name.clone(), ref_sql));
                }
            }
            sql.r#where(substitute_refs(&ew.sql, &pairs));
        }
        // Stage-1 alias filters on main & temporal Aggregation / Query nodes (never on helper/entity CTEs).
        if !node.is_merge()
            && (node.purpose.is_none() || node.purpose == Some("temporal"))
            && node.owner.is_none()
        {
            for tree in &q.stage1_alias_filters {
                if node_covers_stage_tree(node, tree) {
                    if let Some(cond) = render_stage_tree_on_node(&cx, node, tree)? {
                        sql.r#where(cond);
                    }
                }
            }
        }
        // Stage-2 alias & mixed-stage OR filters on root Merge (post-agg, pre-window!).
        if node.is_merge() && node.is_root() {
            for tree in &q.stage2_filters {
                if let Some(cond) = render_stage_tree_on_node(&cx, node, tree)? {
                    sql.r#where(cond);
                }
            }
        }
    }

    if node.group_by() || q.db_setting_bool("force_group_by") {
        let _t = crate::profile::span("sql.group_by");
        for g in group_by_sqls(&cx, node)? {
            sql.group_by(g);
        }
    }

    for (ctx_dim, allowed) in &node.security_filters {
        let Some(allowed) = allowed else {
            // Denied: the node yields no rows.
            sql.r#where("1 = 0".to_string());
            continue;
        };
        let Some(context_ref) = node.field_refs.get(&RefKey::Field(ctx_dim.id)) else { continue };
        let context_sql = ref_to_sql_any(&cx, context_ref, node)?;
        let values: Vec<String> =
            allowed.iter().map(|v| graph.dialect.string_lit(&v.to_lowercase())).collect::<std::result::Result<_, _>>()?;
        sql.r#where(format!("LOWER({}) IN ({})", context_sql, values.join(", ")));
    }

    if graph.dialect.apply_advanced_filtering_on_array_projections() {
        apply_advanced_array_filter_handling(&cx, &mut sql, node)?;
    }

    {
        let _t = crate::profile::span("sql.strategies");
        for strategy in &node.strategies {
            apply_strategy(&cx, &mut sql, node, strategy)?;
        }
    }

    // Suppress ORDER BY on root when Stage-3 outer wrapper will own ORDER BY.
    let defer_order_to_stage3 = node.is_root() && !q.stage3_filters.is_empty();
    if !defer_order_to_stage3 {
        if node.is_root() && !q.def.order_by.is_empty() {
            for ob in &q.def.order_by {
                if let Some(p) = find_node_projection_by_ref(node, &ob.projection_ref) {
                    let mut order_sql = projection_to_sql(&cx, p, node)?;
                    if reaggregate_wrap(&cx, p, node) {
                        order_sql = format!("max({order_sql})");
                    }
                    if let Some(nulls) = ob.nulls {
                        sql.order_raw(graph.dialect.order_by_nulls(&order_sql, ob.dir.sql(), nulls == zsql_spec::NullsOrder::First)?);
                    } else {
                        sql.order(order_sql, ob.dir.sql());
                    }
                }
            }
        } else if node.order_by() {
            for p in node.projections.iter().filter(|p| p.proj.def.order_by.is_some()) {
                let mut order_sql = projection_to_sql(&cx, p, node)?;
                if reaggregate_wrap(&cx, p, node) {
                    order_sql = format!("max({order_sql})");
                }
                let dir = p.proj.def.order_by.unwrap().sql();
                if let Some(nulls) = p.proj.order_by_nulls {
                    sql.order_raw(graph.dialect.order_by_nulls(&order_sql, dir, nulls == zsql_spec::NullsOrder::First)?);
                } else {
                    sql.order(order_sql, dir);
                }
            }
        }
    }

    let _t = crate::profile::span("sql.render");
    Ok(sql.to_sql())
}

// ------------------------------------------------------------------ FROM

/// Rails `Sql::FromClauses#from_clauses`: the root table, then each join
/// once its left side is present.
fn from_clauses<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>) -> Result<Vec<String>> {
    let base = node.universe.clone().expect("query node universe");
    let root = base.root;
    let mut processed = vec![root.id];
    let mut clauses = vec![format!("\n\t{} {}", root.physical_name, node.table_alias(AliasKey::Table(root.id), 'T'))];

    let mut stack: std::collections::VecDeque<_> = node.from_clause_join_defs(cx.semantic).into_iter().collect();
    let stack_size = stack.len();
    let mut missed = 1;
    while let Some(jd) = stack.pop_front() {
        if processed.contains(&jd.left_id) {
            let right = cx.semantic.table(jd.right_id).expect("join right table");
            let left_alias = node.table_alias(AliasKey::Table(jd.left_id), 'T');
            let right_alias = node.table_alias(AliasKey::Table(jd.right_id), 'T');
            let join = to_join(join_type_name(jd.join_type), &right.physical_name, &right_alias)?;
            let cond = replace_ci(&replace_ci(&jd.sql, "left.", &format!("{left_alias}.")), "right.", &format!("{right_alias}."));
            clauses.push(format!("\n\t{join}\n\t\tON {cond}"));
            processed.push(jd.right_id);
            // A placed join may be the left side a missed one waits for:
            // only a whole pass that places nothing is a missing link.
            // Counted over the whole walk, a valid tree whose joins came
            // leaves first ran out of tries (#94).
            missed = 1;
        } else {
            stack.push_back(jd);
            if missed > stack_size {
                return Err(Error::Resolution("Exhausted join tree. Missing link.".into()));
            }
            missed += 1;
        }
    }
    Ok(clauses)
}

fn join_type_name(j: zsql_semantic::JoinType) -> &'static str {
    match j {
        zsql_semantic::JoinType::Inner => "inner",
        zsql_semantic::JoinType::Left => "left",
        zsql_semantic::JoinType::Right => "right",
    }
}

fn to_join(join_type: &str, table: &str, alias: &str) -> Result<String> {
    Ok(match join_type {
        "full" => format!("FULL OUTER JOIN {table} {alias}"),
        "inner" | "join" => format!("JOIN {table} {alias}"),
        "left" => format!("LEFT JOIN {table} {alias}"),
        "right" => format!("RIGHT JOIN {table} {alias}"),
        other => return Err(Error::Resolution(format!("Unsupported join type for Merge node: {other}"))),
    })
}

/// Case-insensitive literal replace, as Rails' `gsub(/left\./i, …)`.
/// The patterns are ASCII (`left.`, `right.`), so a byte-wise scan does.
fn replace_ci(s: &str, pat: &str, with: &str) -> String {
    let (hay, needle) = (s.as_bytes(), pat.as_bytes());
    if needle.is_empty() || hay.len() < needle.len() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < hay.len() {
        if i + needle.len() <= hay.len() && hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            out.push_str(with);
            i += needle.len();
        } else {
            // Copy one whole UTF-8 character.
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Rails `nodes_to_from_clause`: inputs in build order, each joining on the
/// dimension columns it shares with the ones already placed.
fn nodes_to_from_clause<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>) -> Result<Vec<String>> {
    let mut from = Vec::new();
    let mut processed: Vec<NodeId> = Vec::new();
    for input in node.ordered_inputs(cx.graph) {
        if processed.contains(&input) {
            continue;
        }
        let in_node = &cx.graph.nodes[input];
        let alias = node.table_alias(AliasKey::Node(input), in_node.kind.alias_letter());
        let name = in_node.alias(cx.graph);
        if processed.is_empty() {
            from.push(format!("\n\t{name} {alias}"));
        } else {
            let conditions = node_to_join_condition(cx, &processed, input, node)?;
            if conditions.trim().is_empty() {
                from.push(format!("\n\t{}", cx.graph.dialect.cross_join(&format!("{name} {alias}"))?));
            } else {
                from.push(format!("\n\t{}", to_join(&node.join_type, &name, &alias)?));
                from.push(format!("\n\t\tON {conditions}"));
            }
        }
        processed.push(input);
    }
    Ok(from)
}

fn node_to_join_condition<'a>(cx: &Ctx<'_, 'a>, processed: &[NodeId], input: NodeId, node: &Node<'a>) -> Result<String> {
    let in_node = &cx.graph.nodes[input];
    let shared: Vec<String> = processed
        .iter()
        .flat_map(|n| cx.graph.nodes[*n].projections.iter().filter(|p| p.is_dimension()).map(|p| p.proj.column_key()))
        .collect();
    let mut keys: Vec<&Projected<'a>> = Vec::new();
    for p in in_node.projections.iter().filter(|p| p.is_dimension() && shared.contains(&p.proj.column_key())) {
        if !keys.iter().any(|k| k.proj.column_key() == p.proj.column_key()) {
            keys.push(p);
        }
    }
    let mut conditions: Vec<String> = Vec::with_capacity(keys.len());
    for key in keys {
        let left = node_dimension_column(cx, node, input, key);
        let joinable: Vec<NodeId> = processed
            .iter()
            .copied()
            .filter(|n| cx.graph.nodes[*n].projections.iter().any(|p| p.is_dimension() && p.proj.column_key() == key.proj.column_key()))
            .collect();
        let rs: Vec<String> = joinable.iter().map(|n| node_dimension_column(cx, node, *n, key)).collect();
        conditions.push(cx.graph.dialect.null_safe_equals(&left, &rs, effective_key_type(key))?);
    }
    Ok(conditions.join("\n\t\tAND "))
}

/// Effective SQL type of a dimension key for choosing a NULL-safe join sentinel.
/// Calculations and user `customize` decorators fall back to `None` (cast-to-text)
/// because their output type is not guaranteed by the underlying field. Planner-added
/// temporal date-shift `local_decorators` preserve the date/datetime type so Postgres/
/// DuckDB/SQLite never cast `DATE` vs `TIMESTAMP` to mismatched strings.
fn effective_key_type(p: &Projected<'_>) -> Option<&'static str> {
    if p.is_calculation() {
        return None;
    }
    if p.proj.def.decorators.iter().any(|d| d.kind == DecoratorKind::Customize) {
        return None;
    }
    let decs = p.decorators();
    if let Some(ex) = decs.iter().find(|d| d.kind == DecoratorKind::Extract) {
        return Some(match ex.str("extract").unwrap_or("") {
            "day_name" | "month_name" => "string",
            _ => "integer",
        });
    }
    if let Some(tr) = decs.iter().find(|d| d.kind == DecoratorKind::Truncate) {
        match tr.grain() {
            Some("millisecond" | "second" | "minute" | "hour") => return Some("date_time"),
            Some("day" | "week" | "month" | "quarter" | "year") => return Some("date"),
            _ => {}
        }
    }
    match p.field().and_then(|f| f.data_type) {
        Some(DataType::String) => Some("string"),
        Some(DataType::Integer) => Some("integer"),
        Some(DataType::Bigint) => Some("bigint"),
        Some(DataType::Decimal) => Some("decimal"),
        Some(DataType::Boolean) => Some("boolean"),
        Some(DataType::Date) => Some("date"),
        Some(DataType::DateTime) => Some("date_time"),
        Some(DataType::Binary) | None => None,
    }
}

fn node_dimension_column<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, input: NodeId, key: &Projected<'a>) -> String {
    let in_node = &cx.graph.nodes[input];
    let column = in_node.projections.iter().find(|p| p.is_dimension() && p.proj.column_key() == key.proj.column_key()).expect("shared key");
    format!("{}.{}", node.table_alias(AliasKey::Node(input), in_node.kind.alias_letter()), column.alias)
}

// ------------------------------------------------------------------ arrays

/// Rails `Sql::Arrays#apply_advanced_array_filter_handling`: a filtered and
/// projected array column either gets a HAVING on the grouped output (list
/// predicates) or is unnested and read through a derived alias.
fn apply_advanced_array_filter_handling<'a>(cx: &Ctx<'_, 'a>, sql: &mut Builder, node: &Node<'a>) -> Result<()> {
    let array_filters: Vec<&Filtered<'a>> = node
        .filters
        .iter()
        .filter(
            |f| matches!(node.field_refs.get(&RefKey::Field(f.field().id)), Some(Reference::Table { expression, .. }) if expression.array),
        )
        .filter(|f| node.projections.iter().any(|p| p.field().map(|x| x.id == f.field().id).unwrap_or(false)))
        .filter(|f| !f.is_comparison())
        .collect();
    for f in array_filters {
        let Some(r) = node.field_refs.get(&RefKey::Field(f.field().id)) else { continue };
        let exp_sql = ref_to_sql_on_table(cx, r, node)?;
        if matches!(f.predicate, Predicate::InList | Predicate::ExcludeList) {
            let cond = if f.predicate == Predicate::InList { "IN" } else { "NOT IN" };
            let value = f.filter_value.clone().unwrap_or_default();
            sql.having(format!("{} {} ({})", lower_sql(cx, &exp_sql, f.field())?, cond, lit(cx, f, &value)?));
            if !node.group_by() && sql.groupings.is_empty() {
                for g in group_by_sqls(cx, node)? {
                    sql.group_by(g);
                }
            }
        } else {
            unnest_array(cx, sql, &exp_sql, f, node)?;
        }
    }
    Ok(())
}

/// Rails `unnest_array`: cross join the decomposed array and point the
/// projection, grouping and filter at the decomposed value.
fn unnest_array<'a>(cx: &Ctx<'_, 'a>, sql: &mut Builder, exp_sql: &str, f: &Filtered<'a>, node: &Node<'a>) -> Result<()> {
    let table_alias = node.table_alias(AliasKey::Field(f.field().id), 'D');
    let exp = exp_sql.rsplit('.').next().unwrap_or(exp_sql).to_string();
    let unnest_from = cx.graph.dialect.array_unnest_join(exp_sql, &format!("{table_alias}({exp})"))?;
    sql.from(format!(
        "
	{unnest_from}"
    ));
    let new_sql = format!("{table_alias}.{exp}");
    let projected = node.projections.iter().filter(|p| p.field().map(|x| x.id == f.field().id).unwrap_or(false)).count();
    for _ in 0..projected {
        if let Some(i) = sql.selections.iter().position(|s| s.contains(exp_sql)) {
            sql.selections[i] = sql.selections[i].replace(exp_sql, &new_sql);
        }
        if let Some(i) = sql.groupings.iter().position(|g| g.contains(exp_sql)) {
            sql.groupings[i] = new_sql.clone();
        }
        if let Some(i) = sql.where_clauses.iter().position(|w| w.contains(exp_sql)) {
            sql.where_clauses[i] = sql.where_clauses[i].replace(exp_sql, &new_sql);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ strategies

/// Rails `Strategy::SegmentOnTable#apply_strategy`.
fn apply_strategy<'a>(cx: &Ctx<'_, 'a>, sql: &mut Builder, parent: &Node<'a>, strategy: &crate::dag::Strategy<'a>) -> Result<()> {
    let child = &cx.graph.nodes[strategy.node];
    match &strategy.kind {
        crate::dag::StrategyKind::SegmentOnTable { table, join_type, map } => {
            let node_alias = parent.table_alias(AliasKey::Node(strategy.node), child.kind.alias_letter());
            let mut conds = Vec::new();
            for (field, pid) in map {
                let expression = resolve_expression(cx, sql, parent, field, Some(table))?;
                let left = aliased_expression_sql(cx, parent, expression);
                let right = child.projected(*pid).map(|p| p.alias.clone()).unwrap_or_default();
                conds.push(format!("{left} = {node_alias}.{right}"));
            }
            let entry = format!(
                "\n\t{} JOIN {} AS {}\n\t\tON {}",
                join_type.to_uppercase(),
                child.alias(cx.graph),
                node_alias,
                conds.join(" AND\n")
            );
            sql.from(entry);
        }
        crate::dag::StrategyKind::SegmentByJoinKeys { limit } => {
            let is_top_n = limit.is_some() || child.rank_filter.is_some();
            if let Some(n) = limit {
                *child.limit.borrow_mut() = Some(n.clone());
            }
            join_keys_strategy(cx, sql, parent, strategy.node, "INNER JOIN", &[], is_top_n)?;
        }
        crate::dag::StrategyKind::ExcludeByJoinKeys => {
            let node_alias = join_keys_strategy(cx, sql, parent, strategy.node, "LEFT JOIN", &[], false)?;
            let first_key = child
                .projections
                .iter()
                .find(|p| p.is_dimension() && !p.proj.def.is_expansion())
                .map(|p| p.alias.clone())
                .unwrap_or_default();
            sql.r#where(format!("{node_alias}.{first_key} IS NULL"));
        }
        crate::dag::StrategyKind::ExpandByJoinKeys { sid, left } => {
            let keyword = if *left { "LEFT JOIN" } else { "INNER JOIN" };
            // Pair dedupe: a non-equi predicate against the parent's plain copy.
            let dedupe = cx.q.segment(*sid).map(|s| s.def.pair_dedupe).unwrap_or(zsql_spec::PairDedupe::Neq);
            let mut extra = Vec::new();
            if dedupe != zsql_spec::PairDedupe::None {
                let op = if dedupe == zsql_spec::PairDedupe::Lt { "<" } else { "<>" };
                let node_alias = parent.table_alias(AliasKey::Node(strategy.node), child.kind.alias_letter());
                for proj in child.projections.iter().filter(|p| p.proj.def.is_expansion()) {
                    let Some(field) = proj.field() else { continue };
                    let plain = parent.projections.iter().any(|p| {
                        p.is_dimension()
                            && !p.is_calculation()
                            && !p.proj.is_carried()
                            && p.field().map(|f| f.id == field.id).unwrap_or(false)
                    });
                    if !plain {
                        continue;
                    }
                    extra.push((field, op, node_alias.clone(), proj.alias.clone()));
                }
            }
            join_keys_strategy(cx, sql, parent, strategy.node, keyword, &extra, false)?;
        }
        crate::dag::StrategyKind::LodEntityJoin { key_pids, .. } => {
            let node_alias = parent.table_alias(AliasKey::Node(strategy.node), child.kind.alias_letter());
            let mut conds = Vec::new();
            for pid in key_pids {
                let Some(key) = child.projected(*pid) else { continue };
                let left = if parent.is_merge() {
                    let left_input = parent.plain_inputs()[0];
                    node_dimension_column(cx, parent, left_input, key)
                } else {
                    let field = key.field().ok_or_else(|| Error::Resolution("lod entity join key without field".into()))?;
                    let expression = resolve_expression(cx, sql, parent, field, None)?;
                    let mut raw = aliased_expression_sql(cx, parent, expression);
                    for dec in crate::resolved::sorted_decorators(&key.proj.def.decorators) {
                        raw = match dec.kind {
                            DecoratorKind::Truncate => match dec.grain() {
                                None | Some("raw") => raw,
                                Some(g) => cx.graph.dialect.truncate_date(g, &raw)?,
                            },
                            DecoratorKind::Extract => {
                                cx.graph.dialect.extract(dec.str("extract").unwrap_or(""), &raw, dec.bool("abbreviate", true))?
                            }
                            DecoratorKind::Customize => dec.str("custom_sql").unwrap_or("").replace("@expression", &raw),
                            _ => raw,
                        };
                    }
                    raw
                };
                conds.push(format!("{left} = {node_alias}.{}", key.alias));
            }
            let entry = format!(
                "\n\tLEFT JOIN {} AS {}\n\t\tON {}",
                child.alias(cx.graph),
                node_alias,
                conds.join(" AND\n\t\t")
            );
            sql.from(entry);
        }
    }
    Ok(())
}

/// Rails `Strategy::SegmentByJoinKeys#from_entry` and `#on`: join on every
/// projected dimension, plus any extra predicates, returning the alias.
fn join_keys_strategy<'a>(
    cx: &Ctx<'_, 'a>,
    sql: &mut Builder,
    parent: &Node<'a>,
    child_id: NodeId,
    keyword: &str,
    extra: &[(&Field, &str, String, String)],
    null_safe: bool,
) -> Result<String> {
    let child = &cx.graph.nodes[child_id];
    let node_alias = parent.table_alias(AliasKey::Node(child_id), child.kind.alias_letter());
    let mut conds = Vec::new();
    for key in child.projections.iter().filter(|p| p.is_dimension() && !p.proj.def.is_expansion()) {
        let field = key.field().ok_or_else(|| Error::Resolution("join key without field".into()))?;
        let expression = resolve_expression(cx, sql, parent, field, None)?;
        let left = aliased_expression_sql(cx, parent, expression);
        if null_safe {
            let right = vec![format!("{node_alias}.{}", key.alias)];
            conds.push(cx.graph.dialect.null_safe_equals(&left, &right, effective_key_type(key))?);
        } else {
            conds.push(format!("{left} = {node_alias}.{}", key.alias));
        }
    }
    for (field, op, alias, proj_alias) in extra {
        let expression = resolve_expression(cx, sql, parent, field, None)?;
        let left = aliased_expression_sql(cx, parent, expression);
        conds.push(format!("{left} {op} {alias}.{proj_alias}"));
    }
    let entry = format!("\n\t{} {} AS {}\n\t\tON {}", keyword, child.alias(cx.graph), node_alias, conds.join(" AND\n\t\t"));
    sql.from(entry);
    Ok(node_alias)
}

/// Rails `Strategy::Base#resolve_expression`: the field's expression on the
/// parent's side of the join, appending the path's joins when the parent
/// does not walk it yet.
fn resolve_expression<'a>(
    cx: &Ctx<'_, 'a>,
    sql: &mut Builder,
    parent: &Node<'a>,
    field: &Field,
    table: Option<&zsql_semantic::Table>,
) -> Result<&'a Expression> {
    let subtree = parent.subtrees.iter().find(|t| {
        t.paths.iter().any(|p| p.field_id == field.id)
            && table.map(|tb| t.paths.iter().any(|p| p.table_nodes.contains(&tb.id))).unwrap_or(true)
    });
    let path = match subtree {
        None => {
            let base = parent.universe.clone().expect("parent universe");
            let paths = base.paths_for(field.id);
            let path = match table {
                Some(tb) => paths.into_iter().find(|p| p.table_nodes.contains(&tb.id)),
                None => paths.into_iter().next(),
            }
            .ok_or_else(|| {
                Error::Resolution(format!(
                    "Could not find table or path for {} with id: {}.",
                    crate::resolved::field_identity(field),
                    field.id
                ))
            })?;
            append_path_joins(cx, sql, parent, path);
            path
        }
        Some(t) => {
            let paths = t.paths_for(field.id);
            match table {
                Some(tb) => paths.into_iter().find(|p| p.table_nodes.contains(&tb.id)),
                None => paths.into_iter().next(),
            }
            .ok_or_else(|| Error::Resolution(format!("Could not find path for {}", crate::resolved::field_identity(field))))?
        }
    };
    cx.semantic
        .expression_for(path.target_table_id, field.id)
        .ok_or_else(|| Error::Resolution(format!("Could not find expression for {}", crate::resolved::field_identity(field))))
}

fn aliased_expression_sql<'a>(cx: &Ctx<'_, 'a>, parent: &Node<'a>, expression: &Expression) -> String {
    expression_sql(cx, parent, expression)
}

/// Rails `Strategy::Base#append_path_joins`: joins along the path, cheapest
/// first of those whose left table is placed, skipping tables the parent
/// already aliased.
fn append_path_joins<'a>(cx: &Ctx<'_, 'a>, sql: &mut Builder, parent: &Node<'a>, path: &zsql_semantic::Path) {
    let mut jds: Vec<&zsql_semantic::JoinDef> = path.joins.iter().filter_map(|j| cx.semantic.join(*j)).collect();
    jds.sort_by_key(|j| (j.cost, j.id));
    // Cheapest first, as Rails has it, but a join only once its left table
    // is in the FROM. Taken in cost order alone, a two-hop path whose far
    // join is cheaper aliased the middle table on the far join's left, and
    // its own join was then skipped as already there: `ON T3.day_id` with
    // no T3. Should nothing be ready, the cheapest goes, as before.
    while !jds.is_empty() {
        let at = jds.iter().position(|j| parent.table_aliased(&AliasKey::Table(j.left_id))).unwrap_or(0);
        let jd = jds.remove(at);
        if parent.table_aliased(&AliasKey::Table(jd.right_id)) {
            continue;
        }
        let left = parent.table_alias(AliasKey::Table(jd.left_id), 'T');
        let right = parent.table_alias(AliasKey::Table(jd.right_id), 'T');
        let cond = replace_ci(&replace_ci(&jd.sql, "left.", &format!("{left}.")), "right.", &format!("{right}."));
        let right_table = cx.semantic.table(jd.right_id).expect("join right table");
        sql.from(format!(
            "\n\t{} JOIN {} {}\n\t\tON {}",
            join_type_name(jd.join_type).to_uppercase(),
            right_table.physical_name,
            right,
            cond
        ));
    }
}

// ------------------------------------------------------------------ SELECT

fn projection_to_select_sql<'a>(cx: &Ctx<'_, 'a>, p: &Projected<'a>, node: &Node<'a>) -> Result<String> {
    let mut sql = projection_to_sql(cx, p, node)?;
    if reaggregate_wrap(cx, p, node) {
        sql = format!("max({sql})");
    }
    Ok(format!("{} AS {}", sql, cx.graph.dialect.quote(&p.alias)?))
}

fn projection_to_sql<'a>(cx: &Ctx<'_, 'a>, p: &Projected<'a>, node: &Node<'a>) -> Result<String> {
    let r = node
        .get_ref(p.proj.pid, p.proj.field_id())
        .ok_or_else(|| Error::Resolution(format!("No field reference found for projection: {}", p.identity())))?;
    let base = {
        let _t = crate::profile::span(match r {
            Reference::Table { .. } => "sql.select.table_ref",
            Reference::Node { .. } => "sql.select.node_ref",
            _ => "sql.select.multi_ref",
        });
        match r {
            Reference::Table { .. } => ref_to_sql_on_table(cx, r, node)?,
            Reference::Node { .. } => ref_to_sql_on_node(cx, r, node)?,
            Reference::Multi { .. } => ref_to_sql_on_multi(cx, r, node, true)?,
            Reference::Proj { .. } => return Err(Error::Resolution("Unknown reference type".into())),
        }
    };
    let sql = {
        let _t = crate::profile::span("sql.select.decorate");
        decorate(cx, p, node, base)?
    };
    let _t = crate::profile::span("sql.select.mask");
    apply_security_mask(cx, node, p, sql)
}

/// Rails `apply_security_mask`: a triggered projection renders as a CASE
/// on the context dimension.
fn apply_security_mask<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, p: &Projected<'a>, sql: String) -> Result<String> {
    let Some(field) = p.field() else { return Ok(sql) };
    let Some((_, ctx_dim, allowed, mask_value)) = node.security_masks.iter().find(|(fid, ..)| *fid == field.id) else { return Ok(sql) };
    let d = &cx.graph.dialect;
    let mask_lit = if field.data_type == Some(DataType::String) { d.string_lit(mask_value)? } else { "NULL".to_string() };
    // Denied: every value is the mask.
    let Some(allowed) = allowed else { return Ok(mask_lit) };
    let Some(context_ref) = node.field_refs.get(&RefKey::Field(ctx_dim.id)) else {
        return Ok(d.string_lit(mask_value)?);
    };
    let context_sql = ref_to_sql_any(cx, context_ref, node)?;
    let values: Vec<String> = allowed.iter().map(|v| d.string_lit(&v.to_lowercase())).collect::<std::result::Result<_, _>>()?;
    Ok(format!("CASE WHEN LOWER({}) IN ({}) THEN {} ELSE {} END", context_sql, values.join(", "), sql, mask_lit))
}

/// Rails `reaggregable_measure?`: on a grouping merge a plain measure column,
/// or an engine transform of one, takes an identity `max(...)`.
fn reaggregable_measure(cx: &Ctx, p: &Projected, node: &Node) -> bool {
    if !(node.is_merge() && node.group_by()) || !p.is_measure() {
        return false;
    }
    if p.is_calculation() {
        let Some(source) = p.proj.source() else { return false };
        if !source.is_measure() || source.is_calculation() {
            return false;
        }
        if p.proj.has_aggregate_functions(&cx.graph.dialect.aggregate_functions()) {
            return false;
        }
    }
    true
}

/// The wrap goes outside a plain column, inside a window instead.
fn reaggregate_wrap(cx: &Ctx, p: &Projected, node: &Node) -> bool {
    reaggregable_measure(cx, p, node) && !applied_decorators(cx, p, node).iter().any(|d| d.kind == DecoratorKind::Window)
}

fn applied_decorators<'p>(cx: &Ctx, p: &'p Projected, node: &Node) -> Vec<&'p zsql_spec::Decorator> {
    p.decorators().into_iter().filter(|d| d.inline() && can_apply_decorator(cx, d.kind, node)).collect()
}

fn decorate<'a>(cx: &Ctx<'_, 'a>, p: &Projected<'a>, node: &Node<'a>, sql: String) -> Result<String> {
    let mut decs = applied_decorators(cx, p, node);
    decs.sort_by_key(|d| d.priority());
    let mut res = sql;
    for d in decs {
        if d.kind == DecoratorKind::Window && reaggregable_measure(cx, p, node) {
            res = format!("max({res})");
        }
        res = match d.kind {
            DecoratorKind::Truncate => match d.grain() {
                None | Some("raw") => res,
                Some(g) => cx.graph.dialect.truncate_date(g, &res)?,
            },
            DecoratorKind::Extract => cx.graph.dialect.extract(d.str("extract").unwrap_or(""), &res, d.bool("abbreviate", true))?,
            DecoratorKind::Customize => d.str("custom_sql").unwrap_or("").replace("@expression", &res),
            DecoratorKind::Window => window_sql(cx, d, p, node, &res)?,
            DecoratorKind::Contribute | DecoratorKind::Temporalize => res,
        };
    }
    Ok(res)
}

/// Rails `Windower#decorate`.
fn window_sql<'a>(cx: &Ctx<'_, 'a>, d: &zsql_spec::Decorator, _p: &Projected<'a>, node: &Node<'a>, expr: &str) -> Result<String> {
    let function = d.str("function").unwrap_or("");
    let call = match function {
        "lag" | "lead" => format!("{}({}, {})", function, expr, d.int("offset").unwrap_or(0)),
        // NTILE takes the bucket count alone, like the other rank
        // functions: `ntile(expr, n)` is rejected by every engine.
        "ntile" => format!("ntile({})", d.int("buckets").unwrap_or(0)),
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => format!("{function}()"),
        _ => format!("{function}({expr})"),
    };
    // A dimension as a window term. Where the warehouse refuses a grouped
    // expression there (BigQuery), its MAX(): one value per group, so the
    // same order and the same partitions.
    let aggregate_terms = node.group_by() && cx.graph.dialect.get("window_terms_need_aggregate").and_then(|v| v.as_bool()).unwrap_or(false);
    let term = |x: &Projected<'a>| -> Result<String> {
        let sql = projection_to_sql(cx, x, node)?;
        Ok(if aggregate_terms && x.is_dimension() { format!("max({sql})") } else { sql })
    };
    let partition_refs = d.strs("partition_refs");
    let auto_partition = partition_refs.iter().any(|r| r == "-1");
    let mut partitions = Vec::new();
    if auto_partition {
        for x in node
            .projections
            .iter()
            .filter(|x| x.proj.def.axis == "row" && x.is_dimension() && !x.field().map(|f| f.is_date()).unwrap_or(false))
        {
            partitions.push(term(x)?);
        }
    } else if !partition_refs.is_empty() {
        for r in &partition_refs {
            if let Some(pref) = r.strip_prefix("proj:") {
                if let Some(x) = find_node_projection_by_ref(node, pref) {
                    partitions.push(term(x)?);
                }
            } else if let Some(x) = node.projections.iter().find(|x| x.proj.def.field_uid.as_deref() == Some(r.as_str())) {
                partitions.push(term(x)?);
            }
        }
    }
    let resolve_order_proj = |key: &str| -> Option<&Projected<'a>> {
        if let Some(pref) = key.strip_prefix("proj:") {
            find_node_projection_by_ref(node, pref)
        } else {
            node.projections.iter().find(|x| x.proj.def.field_uid.as_deref() == Some(key))
        }
    };
    let mut orders = Vec::new();
    if let Some(serde_json::Value::Array(items)) = d.attrs.get("order_by") {
        for item in items {
            let Some(obj) = item.as_object() else { continue };
            let key = obj.get("field").and_then(serde_json::Value::as_str).unwrap_or("");
            let dir = obj.get("dir").and_then(serde_json::Value::as_str).unwrap_or("asc");
            let nulls = obj.get("nulls").and_then(serde_json::Value::as_str);
            let expr_sql = if key == "-1" {
                let dates: Vec<&Projected<'a>> = node.projections.iter().filter(|x| x.field().map(|f| f.is_date()).unwrap_or(false)).collect();
                match dates.iter().find(|x| x.proj.def.axis == "x").or(dates.first()) {
                    Some(dt) => term(dt)?,
                    None => continue,
                }
            } else if let Some(x) = resolve_order_proj(key) {
                term(x)?
            } else {
                continue;
            };
            if let Some(n) = nulls {
                orders.push(cx.graph.dialect.order_by_nulls(&expr_sql, dir, n == "first")?);
            } else {
                orders.push(format!("{expr_sql} {dir}"));
            }
        }
    } else {
        let order_by = d.map("order_by");
        if let Some((_, dir)) = order_by.iter().find(|(k, _)| k == "-1") {
            let dates: Vec<&Projected<'a>> = node.projections.iter().filter(|x| x.field().map(|f| f.is_date()).unwrap_or(false)).collect();
            if let Some(dt) = dates.iter().find(|x| x.proj.def.axis == "x").or(dates.first()) {
                let direction = if dir == "desc" { " desc" } else { "" };
                orders.push(format!("{}{}", term(dt)?, direction));
            }
        } else if !order_by.is_empty() {
            // Preserve projection-order matching for legacy map form when keys are field uids,
            // and also handle `proj:` keys for measure/calc targets.
            for (k, dir) in &order_by {
                if let Some(x) = resolve_order_proj(k) {
                    orders.push(format!("{} {}", term(x)?, dir));
                }
            }
        }
    }
    // No order given. Rails leaves the clause empty here, which makes a
    // rank window rank every row the same, so this is a deliberate
    // divergence from it: order by what the author named. The functions
    // that keep the expression as their argument take the query's date
    // instead, falling back to the expression when there is no date.
    let mut supplied_order = false;
    if orders.is_empty() {
        const RANKS: [&str; 6] = ["rank", "dense_rank", "row_number", "percent_rank", "cume_dist", "ntile"];
        const OFFSETS: [&str; 4] = ["lag", "lead", "first_value", "last_value"];
        if RANKS.contains(&function) {
            orders.push(format!("{expr} desc"));
            supplied_order = true;
        } else if OFFSETS.contains(&function) {
            let dates: Vec<&Projected<'a>> = node.projections.iter().filter(|x| x.field().map(|f| f.is_date()).unwrap_or(false)).collect();
            match dates.iter().find(|x| x.proj.def.axis == "x").or_else(|| dates.first()) {
                Some(dt) => orders.push(term(dt)?),
                None => orders.push(expr.to_string()),
            }
            supplied_order = true;
        }
    }
    // `last_value` with ORDER BY always defaults to RANGE BETWEEN UNBOUNDED PRECEDING
    // AND CURRENT ROW in SQL (returning the current row!), so emit the full partition
    // frame whenever `last_value` has an ORDER BY unless an explicit `frame` or `moving`
    // mode overrides it (§8.3).
    let whole_partition =
        (supplied_order && function == "first_value") || (function == "last_value" && !orders.is_empty());
    let mut win = format!("{call} OVER (");
    if !partitions.is_empty() {
        win.push_str(&format!("PARTITION BY {}", partitions.join(", ")));
    }
    if !orders.is_empty() {
        win.push_str(&format!(" ORDER BY {}", orders.join(", ")));
    }
    if let Some(frame_obj) = d.attrs.get("frame").and_then(serde_json::Value::as_object) {
        let unit = frame_obj.get("unit").and_then(serde_json::Value::as_str).unwrap_or("rows").to_uppercase();
        let start = format_frame_bound(frame_obj.get("start"));
        let end = format_frame_bound(frame_obj.get("end"));
        win.push_str(&format!(" {unit} BETWEEN {start} AND {end}"));
    } else if d.str("mode") == Some("moving") {
        win.push_str(&format!(" ROWS BETWEEN {} PRECEDING AND CURRENT ROW", d.int("size").unwrap_or(0)));
    } else if whole_partition {
        win.push_str(" ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING");
    }
    win.push(')');
    Ok(win)
}

fn format_frame_bound(v: Option<&serde_json::Value>) -> String {
    let Some(v) = v else { return "CURRENT ROW".into() };
    if let Some(n) = v.as_i64() {
        return match n.cmp(&0) {
            std::cmp::Ordering::Less => format!("{} PRECEDING", -n),
            std::cmp::Ordering::Equal => "CURRENT ROW".into(),
            std::cmp::Ordering::Greater => format!("{n} FOLLOWING"),
        };
    }
    let s = v.as_str().unwrap_or("current_row").trim().to_ascii_lowercase();
    if let Ok(n) = s.parse::<i64>() {
        return match n.cmp(&0) {
            std::cmp::Ordering::Less => format!("{} PRECEDING", -n),
            std::cmp::Ordering::Equal => "CURRENT ROW".into(),
            std::cmp::Ordering::Greater => format!("{n} FOLLOWING"),
        };
    }
    match s.as_str() {
        "unbounded_preceding" | "unbounded preceding" => "UNBOUNDED PRECEDING".into(),
        "current_row" | "current row" => "CURRENT ROW".into(),
        "unbounded_following" | "unbounded following" => "UNBOUNDED FOLLOWING".into(),
        other => other.to_uppercase(),
    }
}

/// Truncate and extract are intermediate-pass decorators.
fn can_apply_decorator(cx: &Ctx, kind: DecoratorKind, node: &Node) -> bool {
    let (final_pass, intermediate) = match kind {
        DecoratorKind::Truncate | DecoratorKind::Extract | DecoratorKind::Customize => (false, true),
        DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize => (true, false),
    };
    let root = cx.graph.root() == node.id;
    let only_strategies = node.inputs.iter().all(|i| node.is_strategy_input(*i));
    (root && final_pass) || (!root && intermediate) || (root && !final_pass && only_strategies)
}

fn group_by_sqls<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>) -> Result<Vec<String>> {
    node.projections.iter().filter(|p| p.is_dimension()).map(|p| projection_to_sql(cx, p, node)).collect()
}

// ------------------------------------------------------------------ references

fn expression_sql<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, exp: &Expression) -> String {
    let _t = crate::profile::span("sql.qualify");
    let alias = node.table_alias(AliasKey::Table(exp.table_id), 'T');
    qualify(exp.sql.as_deref().unwrap_or_default(), &exp.column_refs, &cx.graph.dialect, &alias)
}

fn ref_to_sql_on_table<'a>(cx: &Ctx<'_, 'a>, r: &Reference<'a>, node: &Node<'a>) -> Result<String> {
    match r {
        Reference::Table { expression, .. } => Ok(expression_sql(cx, node, expression)),
        _ => Err(Error::Resolution("not a table reference".into())),
    }
}

fn ref_to_sql_on_node<'a>(cx: &Ctx<'_, 'a>, r: &Reference<'a>, node: &Node<'a>) -> Result<String> {
    let Reference::Node { entity, node: src } = r else {
        return Err(Error::Resolution("not a node reference".into()));
    };
    let src_node = &cx.graph.nodes[*src];
    let ref_alias = match entity {
        Entity::Proj(p) => src_node.projected(p.pid).map(|x| x.alias.clone()),
        Entity::Field(f) => src_node.projections.iter().find(|x| x.field().map(|y| y.id == f.id).unwrap_or(false)).map(|x| x.alias.clone()),
    }
    .ok_or_else(|| Error::Resolution("The entity was not found in the node its linked to.".into()))?;
    Ok(format!("{}.{}", node.table_alias(AliasKey::Node(*src), src_node.kind.alias_letter()), ref_alias))
}

/// Rails `Reference#entity_alias`: the name a formula uses for this source.
fn entity_alias(entity: &Entity) -> String {
    match entity {
        Entity::Proj(p) => {
            if p.alias().starts_with("__") || p.is_filtered() {
                p.alias()
            } else {
                p.field.map(|f| f.name.clone()).unwrap_or_else(|| p.alias())
            }
        }
        Entity::Field(f) => f.name.clone(),
    }
}

fn ref_to_sql_on_multi<'a>(cx: &Ctx<'_, 'a>, r: &Reference<'a>, node: &Node<'a>, coalesce_dims: bool) -> Result<String> {
    let Reference::Multi { expression, sources, .. } = r else {
        return Err(Error::Resolution("not a multi reference".into()));
    };
    if let Some(exp) = expression {
        let mut base_sql = exp.sql();
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(sources.len());
        for rr in sources {
            let ref_sql = match rr {
                Reference::Table { expression: rexp, .. } => {
                    let s = ref_to_sql_on_table(cx, rr, node)?;
                    if exp.is_semantic(rexp) {
                        base_sql = s.clone();
                    }
                    s
                }
                Reference::Node { .. } => ref_to_sql_on_node(cx, rr, node)?,
                Reference::Proj { proj, .. } => {
                    let p = node.projected(proj.pid).ok_or_else(|| Error::Resolution("projection ref missing".into()))?;
                    projection_to_sql(cx, p, node)?
                }
                Reference::Multi { .. } => ref_to_sql_on_multi(cx, rr, node, coalesce_dims)?,
            };
            let name = match rr {
                Reference::Table { entity, .. } | Reference::Node { entity, .. } | Reference::Multi { entity, .. } => entity_alias(entity),
                // A projection reference uses the projection's true alias, unless
                // bound by field name for an inlined PostAgg over a decorated dim.
                Reference::Proj { proj, by_field } => {
                    if *by_field {
                        proj.field.map(|f| f.name.clone()).unwrap_or_else(|| proj.alias())
                    } else {
                        proj.alias()
                    }
                }
            };
            pairs.push((name, ref_sql));
        }
        // One pass over the formula: SQL put in for one reference is never
        // read again as another (`T0.[sales]`, quoted the SQL Server way,
        // was once taken for `[sales]`). An operand keeps its own
        // precedence: `[Gross] / [Baskets]` over `sum(a) + sum(b)` divides
        // the sum.
        let base_sql = substitute_refs(&base_sql, &pairs);
        Ok(base_sql)
    } else {
        let node_refs = r.node_refs();
        if coalesce_dims && node_refs.len() > 1 {
            let parts: Vec<String> = node_refs.iter().map(|nr| ref_to_sql_on_node(cx, nr, node)).collect::<Result<_>>()?;
            Ok(format!("COALESCE({})", parts.join(", ")))
        } else {
            let first = node_refs.first().ok_or_else(|| Error::Resolution("multi reference without sources".into()))?;
            ref_to_sql_on_node(cx, first, node)
        }
    }
}

fn ref_to_sql_any<'a>(cx: &Ctx<'_, 'a>, r: &Reference<'a>, node: &Node<'a>) -> Result<String> {
    match r {
        Reference::Table { .. } => ref_to_sql_on_table(cx, r, node),
        Reference::Node { .. } => ref_to_sql_on_node(cx, r, node),
        Reference::Multi { .. } => ref_to_sql_on_multi(cx, r, node, false),
        Reference::Proj { .. } => Err(Error::Resolution("unexpected projection reference".into())),
    }
}

// ------------------------------------------------------------------ filters

/// A node's slice of the query's filter tree, with greedy clauses spliced in.
#[derive(Debug, Clone)]
enum PTree {
    Group(String, Vec<PTree>),
    Filter(usize),
    Clause(String),
}

impl PTree {
    fn size(&self) -> usize {
        match self {
            PTree::Group(_, kids) => kids.iter().map(PTree::size).sum(),
            PTree::Filter(_) => 1,
            PTree::Clause(_) => 0,
        }
    }
    fn depth(&self) -> usize {
        match self {
            PTree::Group(_, kids) => 1 + kids.iter().map(PTree::depth).max().unwrap_or(0),
            _ => 0,
        }
    }
}

fn prune(tree: &FilledTree, filters: &[&Filtered]) -> PTree {
    match tree {
        FilledTree::Leaf(fid) => match filters.iter().position(|f| f.fid() == *fid) {
            Some(i) => PTree::Filter(i),
            None => PTree::Clause(String::new()), // dropped below
        },
        FilledTree::Group(op, kids) => {
            let kept: Vec<PTree> = kids
                .iter()
                .filter_map(|k| match k {
                    FilledTree::Group(..) => {
                        let p = prune(k, filters);
                        if let PTree::Group(_, ref inner) = p {
                            if inner.is_empty() {
                                return None;
                            }
                        }
                        Some(p)
                    }
                    FilledTree::Leaf(_) => match prune(k, filters) {
                        PTree::Filter(i) => Some(PTree::Filter(i)),
                        _ => None,
                    },
                })
                .collect();
            PTree::Group(op.clone(), kept)
        }
    }
}

fn insert_after(tree: &mut PTree, target: usize, clause: String) -> bool {
    if let PTree::Group(_, kids) = tree {
        for i in 0..kids.len() {
            match &mut kids[i] {
                PTree::Filter(f) if *f == target => {
                    kids.insert(i + 1, PTree::Clause(clause));
                    return true;
                }
                // Not a match guard: the guard would borrow `kids` a
                // second time while the arm holds it.
                #[allow(clippy::collapsible_match)]
                PTree::Group(..) => {
                    if insert_after(&mut kids[i], target, clause.clone()) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn filter_indices(tree: &PTree, out: &mut Vec<usize>) {
    match tree {
        PTree::Group(_, kids) => kids.iter().for_each(|k| filter_indices(k, out)),
        PTree::Filter(i) => out.push(*i),
        PTree::Clause(_) => {}
    }
}

fn translate_node_filters_to_sql<'a>(cx: &Ctx<'_, 'a>, sql: &mut Builder, node: &Node<'a>) -> Result<()> {
    let where_filters = node.where_filters();
    let having_filters = node.having_filters();
    // A filtered-slice node carries its own combined filter tree; an imported
    // segment node prunes against its own tree; otherwise use the query's tree.
    let tree = node
        .filter_tree
        .as_ref()
        .or_else(|| node.owner.as_ref().map(|o| &o.tree))
        .unwrap_or(&cx.q.tree);
    let mut subtree = prune(tree, &where_filters);
    let measure_tree = if node.group_by() { Some(prune(tree, &having_filters)) } else { None };

    if cx.graph.dialect.greedy_apply_date_filters() {
        apply_greedy_date_filters(cx, &mut subtree, &where_filters, node)?;
    }

    if subtree.size() > 0 {
        let rendered = render_tree(cx, &subtree, &where_filters, node, 1)?;
        if let Some(r) = rendered {
            sql.r#where(r);
        }
    }
    if let Some(mt) = measure_tree {
        if mt.size() > 0 {
            if let Some(r) = render_tree(cx, &mt, &having_filters, node, 1)? {
                sql.having(r);
            }
        }
    }
    Ok(())
}

/// Swaps leaves to SQL then joins: flat trees on one line per condition,
/// nested ones with parenthesised groups.
fn render_tree<'a>(cx: &Ctx<'_, 'a>, tree: &PTree, filters: &[&Filtered<'a>], node: &Node<'a>, depth: usize) -> Result<Option<String>> {
    let PTree::Group(op, kids) = tree else { return Ok(None) };
    let operator = op.to_uppercase();
    let mut conditions: Vec<String> = Vec::new();
    for k in kids {
        match k {
            PTree::Filter(i) => {
                if let Some(s) = filter_to_sql(cx, node, filters[*i])? {
                    conditions.push(s);
                }
            }
            PTree::Clause(c) => conditions.push(c.clone()),
            PTree::Group(..) => {
                if let Some(inner) = render_tree(cx, k, filters, node, depth + 1)? {
                    let inner_tabs = "\t".repeat(depth + 1);
                    conditions.push(format!("(\n{inner_tabs}{inner})"));
                }
            }
        }
    }
    if conditions.is_empty() {
        return Ok(None);
    }
    let sep = if tree.depth() == 1 && depth == 1 { format!("\n\t{operator} ") } else { format!("\n{}{operator} ", "\t".repeat(depth)) };
    Ok(Some(conditions.join(&sep)))
}

fn apply_greedy_date_filters<'a>(cx: &Ctx<'_, 'a>, subtree: &mut PTree, filters: &[&Filtered<'a>], node: &Node<'a>) -> Result<()> {
    let mut idx = Vec::new();
    filter_indices(subtree, &mut idx);
    for i in idx {
        let f = filters[i];
        if !f.is_date() {
            continue;
        }
        let greedy: Vec<&Expression> = match node.field_refs.get(&RefKey::Field(f.field().id)) {
            Some(Reference::Table { greedy, .. }) => greedy.clone(),
            _ => vec![],
        };
        for exp in greedy {
            if let Ok(clause) = expressed_filter_to_sql(cx, exp, node, f) {
                insert_after(subtree, i, clause);
            }
        }
    }
    Ok(())
}

fn expressed_filter_to_sql<'a>(cx: &Ctx<'_, 'a>, exp: &Expression, node: &Node<'a>, f: &Filtered<'a>) -> Result<String> {
    let sql = expression_sql(cx, node, exp);
    if f.field().is_date() && f.predicate != Predicate::InList && f.predicate != Predicate::ExcludeList {
        let value = f.filter_value.as_deref().unwrap_or("");
        dates::filter_sql(&cx.graph.dialect, f.field(), &sql, f.predicate, value, f.filter_value_end.as_deref(), f.shift)
            .map_err(Error::Resolution)
    } else if f.predicate == Predicate::Between {
        Ok(format!(
            "{} BETWEEN {} AND {}",
            sql,
            lit(cx, f, f.filter_value.as_deref().unwrap_or(""))?,
            lit(cx, f, f.filter_value_end.as_deref().unwrap_or(""))?
        ))
    } else {
        let op =
            predicate_op(f.predicate).ok_or_else(|| Error::Resolution(format!("Unsupported filter predicate: {}", f.predicate.name())))?;
        Ok(format!("{} {} {}", lower_sql(cx, &sql, f.field())?, op, lit(cx, f, f.filter_value.as_deref().unwrap_or(""))?))
    }
}

fn predicate_op(p: Predicate) -> Option<&'static str> {
    Some(match p {
        Predicate::Equals => "=",
        Predicate::DoesNotEqual => "!=",
        Predicate::Between => "BETWEEN",
        Predicate::GreaterThan => ">",
        Predicate::GreaterThanOrEqualTo => ">=",
        Predicate::LessThan => "<",
        Predicate::LessThanOrEqualTo => "<=",
        Predicate::InList => "IN",
        Predicate::ExcludeList => "NOT IN",
        Predicate::StartsWith | Predicate::Contains | Predicate::EndsWith | Predicate::Keyword => "LIKE",
        Predicate::IsNull => "IS NULL",
        Predicate::IsNotNull => "IS NOT NULL",
        Predicate::DoesNotStartWith | Predicate::DoesNotContain | Predicate::DoesNotEndWith => "NOT LIKE",
        Predicate::TopN | Predicate::Custom => return None,
    })
}

fn filter_expression_sql<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, f: &Filtered<'a>) -> Result<String> {
    let r = node
        .field_refs
        .get(&RefKey::Field(f.field().id))
        .ok_or_else(|| Error::Resolution(format!("No field reference found for filter on {}", f.field().name)))?;
    let sql = ref_to_sql_any(cx, r, node)?;
    let wrap = node.is_merge() && node.group_by() && f.is_measure();
    Ok(if wrap { format!("max({sql})") } else { sql })
}

/// A filter comparing two fields: each side is its column, lower-cased
/// when a string as a literal is, and a measure re-aggregated on a
/// grouping merge as `filter_expression_sql` does. Lowering has already
/// checked the sides share a type and the predicate suits it.
fn comparison_to_sql<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, f: &Filtered<'a>) -> Result<String> {
    use Predicate::*;
    let side = |field: &'a Field| -> Result<String> {
        let r = node
            .field_refs
            .get(&RefKey::Field(field.id))
            .ok_or_else(|| Error::Resolution(format!("No field reference found for filter on {}", field.name)))?;
        if r.expression().map(|e| e.array).unwrap_or(false) {
            return Err(Error::Resolution(format!("{} is an array, and a filter compares single values with another field", field.name)));
        }
        let sql = ref_to_sql_any(cx, r, node)?;
        let sql = if node.is_merge() && node.group_by() && field.is_measure() { format!("max({sql})") } else { sql };
        // An operand of the comparison: `[Flag] = [Other]` over `a OR b`.
        lower_sql(cx, &sql, field).map(|s| as_comparand(&s))
    };
    let lhs = side(f.field())?;
    let rhs = f.others().iter().map(|o| side(o)).collect::<Result<Vec<_>>>()?;
    let d = &cx.graph.dialect;
    let not = |s: String| format!("NOT ({s})");
    Ok(match f.predicate {
        Between => format!("{lhs} BETWEEN {} AND {}", rhs[0], rhs[1]),
        Contains => d.string_contains(&lhs, &rhs[0])?,
        StartsWith => d.string_starts_with(&lhs, &rhs[0])?,
        EndsWith => d.string_ends_with(&lhs, &rhs[0])?,
        DoesNotContain => not(d.string_contains(&lhs, &rhs[0])?),
        DoesNotStartWith => not(d.string_starts_with(&lhs, &rhs[0])?),
        DoesNotEndWith => not(d.string_ends_with(&lhs, &rhs[0])?),
        Equals | DoesNotEqual | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo => {
            format!("{lhs} {} {}", predicate_op(f.predicate).expect("comparison operator"), rhs[0])
        }
        other => return Err(Error::Resolution(format!("Predicate {} cannot compare two fields", other.name()))),
    })
}

fn filter_to_sql<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, f: &Filtered<'a>) -> Result<Option<String>> {
    use Predicate::*;
    if f.is_comparison() {
        return comparison_to_sql(cx, node, f).map(Some);
    }
    let value = f.filter_value.clone().unwrap_or_default();
    // A date range: each predicate takes the bound of the value's period
    // it needs, written half-open (docs/time-resolution.md).
    if f.field().is_date()
        && matches!(f.predicate, Equals | DoesNotEqual | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo | Between)
    {
        let sql = as_comparand(&filter_expression_sql(cx, node, f)?);
        return dates::filter_sql(&cx.graph.dialect, f.field(), &sql, f.predicate, &value, f.filter_value_end.as_deref(), f.shift)
            .map(Some)
            .map_err(Error::Resolution);
    }
    let out = match f.predicate {
        TopN => return Ok(None),
        Custom => return Err(Error::Unimplemented("custom predicate")),
        Equals | DoesNotEqual | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo => {
            // Each field's SQL is an operand of its predicate: `Flag = true`
            // over `a OR b` is `(a OR b) = true`, not `a OR (b = true)`.
            let sql = filter_expression_sql(cx, node, f)?;
            format!("{} {} {}", as_comparand(&lower_sql(cx, &sql, f.field())?), predicate_op(f.predicate).unwrap(), lit(cx, f, &value)?)
        }
        Between => {
            let sql = as_comparand(&filter_expression_sql(cx, node, f)?);
            format!("{} BETWEEN {} AND {}", sql, lit(cx, f, &value)?, lit(cx, f, f.filter_value_end.as_deref().unwrap_or(""))?)
        }
        InList | ExcludeList => {
            let sql = filter_expression_sql(cx, node, f)?;
            let is_array =
                matches!(node.field_refs.get(&RefKey::Field(f.field().id)), Some(r) if r.expression().map(|e| e.array).unwrap_or(false));
            let list = lit(cx, f, &value)?;
            if is_array {
                if f.predicate == InList {
                    cx.graph.dialect.array_in_list(&sql, &list)?
                } else {
                    cx.graph.dialect.array_exclude_list(&sql, &list)?
                }
            } else {
                let op = if f.predicate == InList { "IN" } else { "NOT IN" };
                format!("{} {} ({})", as_comparand(&lower_sql(cx, &sql, f.field())?), op, list)
            }
        }
        IsNull => format!("{} IS NULL", as_comparand(&filter_expression_sql(cx, node, f)?)),
        IsNotNull => format!("{} IS NOT NULL", as_comparand(&filter_expression_sql(cx, node, f)?)),
        // A pattern is a string literal like any other value: the
        // dialect quotes it, so a value holding a quote cannot end the
        // literal and continue the WHERE clause.
        Keyword => {
            let sql = as_comparand(&lower_sql(cx, &filter_expression_sql(cx, node, f)?, f.field())?);
            let d = &cx.graph.dialect;
            let parts: Vec<String> = value
                .split(',')
                .map(|v| Ok(format!("{sql} LIKE {}", d.string_lit(&format!("%{}%", v.trim().to_lowercase()))?)))
                .collect::<Result<_>>()?;
            format!("({})", parts.join(" OR "))
        }
        StartsWith | Contains | EndsWith | DoesNotStartWith | DoesNotContain | DoesNotEndWith => {
            let sql = as_comparand(&lower_sql(cx, &filter_expression_sql(cx, node, f)?, f.field())?);
            let val = value.trim().to_lowercase();
            let pattern = match f.predicate {
                StartsWith | DoesNotStartWith => format!("{val}%"),
                EndsWith | DoesNotEndWith => format!("%{val}"),
                _ => format!("%{val}%"),
            };
            let op = if matches!(f.predicate, StartsWith | Contains | EndsWith) { "LIKE" } else { "NOT LIKE" };
            format!("{sql} {op} {}", cx.graph.dialect.string_lit(&pattern)?)
        }
    };
    Ok(Some(out))
}

/// Rails `Filters#lit`.
fn lit<'a>(cx: &Ctx<'_, 'a>, f: &Filtered<'a>, value: &str) -> Result<String> {
    let field = f.field();
    let d = &cx.graph.dialect;
    if field.is_date() {
        // A list of dates: each its period's start.
        let items =
            if matches!(f.predicate, Predicate::InList | Predicate::ExcludeList) { split_list(value) } else { vec![value.to_string()] };
        let lits = items
            .iter()
            .map(|v| {
                let v = v.trim().trim_matches(|c| c == '\'' || c == '"');
                dates::resolve(d, field, v, f.shift).and_then(|p| dates::moment_lit(d, field, p.start))
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::Resolution)?;
        return Ok(lits.join(", "));
    }
    let is_string = field.data_type == Some(DataType::String);
    if matches!(f.predicate, Predicate::InList | Predicate::ExcludeList) {
        let items: Vec<String> = split_list(value)
            .into_iter()
            .map(|item| if is_string { d.string_lit(&item.trim().to_lowercase()).map_err(Error::from) } else { bare_lit(d, &item) })
            .collect::<Result<_>>()?;
        return Ok(items.join(", "));
    }
    if is_string {
        return Ok(d.string_lit(&value.trim().to_lowercase())?);
    }
    bare_lit(d, value)
}

/// A value for a field that is not a string: a number or a boolean goes
/// into the SQL as it is, anything else goes in quoted, so no text ever
/// reaches the statement bare.
fn bare_lit(d: &zsql_dialect::Dialect, value: &str) -> Result<String> {
    let v = value.trim();
    if v.parse::<f64>().is_ok_and(f64::is_finite) || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
        return Ok(v.to_string());
    }
    Ok(d.string_lit(v)?)
}

/// Commas outside quotes split the list; quoted items keep their quotes.
pub fn split_list(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in value.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                cur.push(c);
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            None if c == ',' => {
                out.push(std::mem::take(&mut cur));
            }
            None => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn lower_sql(cx: &Ctx, sql: &str, field: &Field) -> Result<String> {
    // Already lower-cased by its own expression: `lower(...)` at the
    // front, not a column that happens to be called `follower`.
    if sql.trim_start().get(..6).is_some_and(|head| head.eq_ignore_ascii_case("lower(")) {
        return Ok(sql.to_string());
    }
    if field.data_type == Some(DataType::String) {
        return Ok(cx.graph.dialect.lower_case(sql)?);
    }
    Ok(sql.to_string())
}

// ------------------------------------------------------------------ Phase 4: RankFilter & Stage 1/2/3 alias filters

fn render_rank_filter<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, rf: &crate::dag::RankFilter) -> Result<String> {
    let input = node
        .plain_inputs()
        .first()
        .copied()
        .ok_or_else(|| Error::Resolution("rank_filter node has no input".into()))?;
    let in_node = &cx.graph.nodes[input];
    let in_cte = in_node.alias(cx.graph);
    let in_alias = node.table_alias(AliasKey::Node(input), in_node.kind.alias_letter());

    let col_on_in = |pid: usize| -> Result<String> {
        in_node
            .projected(pid)
            .map(|p| p.alias.clone())
            .ok_or_else(|| Error::Resolution(format!("rank_filter missing column pid {pid} on input")))
    };

    let mut key_cols: Vec<String> = Vec::new();
    let mut part_exprs: Vec<String> = Vec::new();
    for &pid in &rf.partition_pids {
        let col = col_on_in(pid)?;
        part_exprs.push(format!("{in_alias}.{col}"));
        key_cols.push(col);
    }
    let ranked_col = col_on_in(rf.ranked_dim_pid)?;
    key_cols.push(ranked_col.clone());
    let metric_col = col_on_in(rf.metric_pid)?;

    let rn_fn = if rf.with_ties { "RANK()" } else { "ROW_NUMBER()" };
    let part_clause = if part_exprs.is_empty() {
        String::new()
    } else {
        format!("PARTITION BY {} ", part_exprs.join(", "))
    };
    let dir_sql = rf.direction.sql().to_uppercase();
    let metric_order = cx.graph.dialect.order_by_nulls(&format!("{in_alias}.{metric_col}"), &dir_sql, false)?;
    let tiebreak = if rf.with_ties { String::new() } else { format!(", {in_alias}.{ranked_col} ASC") };

    let outer_select: Vec<String> = node
        .projections
        .iter()
        .map(|p| -> Result<String> {
            let src = col_on_in(p.proj.pid).unwrap_or_else(|_| p.alias.clone());
            let q_alias = cx.graph.dialect.quote(&p.alias)?;
            Ok(format!("__ranked.{src} AS {q_alias}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let inner_select: Vec<String> = key_cols
        .iter()
        .map(|c| -> Result<String> {
            let q_col = cx.graph.dialect.quote(c)?;
            Ok(format!("{in_alias}.{c} AS {q_col}"))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(format!(
        "SELECT\n\t{}\nFROM (\n\tSELECT\n\t\t{},\n\t\t{rn_fn} OVER ({part_clause}ORDER BY {metric_order}{tiebreak}) AS __rn\n\tFROM {in_cte} {in_alias}\n) __ranked\nWHERE __ranked.__rn <= {}",
        outer_select.join(",\n\t"),
        inner_select.join(",\n\t\t"),
        rf.limit
    ))
}

fn proj_chain_has_ref(p: &crate::resolved::ResolvedProjection, pref: &str) -> bool {
    if p.def.reference == pref {
        return true;
    }
    let mut cur = p.source();
    while let Some(s) = cur {
        if s.def.reference == pref {
            return true;
        }
        cur = s.source();
    }
    false
}

fn proj_chain_has_pid(p: &crate::resolved::ResolvedProjection, pid: usize) -> bool {
    if p.pid == pid {
        return true;
    }
    let mut cur = p.source();
    while let Some(s) = cur {
        if s.pid == pid {
            return true;
        }
        cur = s.source();
    }
    false
}

fn find_node_projection_by_ref<'n, 'a>(node: &'n Node<'a>, pref: &str) -> Option<&'n Projected<'a>> {
    node.projections.iter().find(|p| proj_chain_has_ref(&p.proj, pref))
}

fn find_node_projection_by_pid<'n, 'a>(node: &'n Node<'a>, pid: usize) -> Option<&'n Projected<'a>> {
    node.projections.iter().find(|p| proj_chain_has_pid(&p.proj, pid))
}

fn node_covers_stage_tree(node: &Node, tree: &crate::resolved::StageTree) -> bool {
    match tree {
        crate::resolved::StageTree::Group(_, kids) => kids.iter().all(|k| node_covers_stage_tree(node, k)),
        crate::resolved::StageTree::Leaf(sf) => {
            let has_leaf = |leaf: &crate::resolved::StageLeaf| match leaf {
                crate::resolved::StageLeaf::Proj(p) => find_node_projection_by_pid(node, p.pid).is_some(),
                crate::resolved::StageLeaf::Field(f) => {
                    node.field_refs.contains_key(&RefKey::Field(f.id))
                        || node.projections.iter().any(|p| p.field().map(|x| x.id == f.id).unwrap_or(false))
                }
            };
            has_leaf(&sf.target) && sf.others.iter().all(has_leaf)
        }
    }
}

fn stage_leaf_data_type(leaf: &crate::resolved::StageLeaf) -> Option<DataType> {
    match leaf {
        crate::resolved::StageLeaf::Field(f) => f.data_type,
        crate::resolved::StageLeaf::Proj(p) => {
            if p.is_calculation() {
                p.def.calculation_data_type.as_deref().and_then(DataType::from_name).or(Some(DataType::Decimal))
            } else if p.def.decorators.iter().any(|d| d.kind == DecoratorKind::Window) {
                Some(DataType::Decimal)
            } else if p.def.decorators.iter().any(|d| matches!(d.kind, DecoratorKind::Contribute | DecoratorKind::Temporalize)) {
                Some(DataType::Decimal)
            } else if let Some(ex) = p.def.decorators.iter().find(|d| d.kind == DecoratorKind::Extract) {
                match ex.str("extract").unwrap_or("") {
                    "day_name" | "month_name" => Some(DataType::String),
                    _ => Some(DataType::Integer),
                }
            } else {
                p.field.and_then(|f| f.data_type)
            }
        }
    }
}

fn stage_leaf_sql_on_node<'a>(cx: &Ctx<'_, 'a>, node: &Node<'a>, leaf: &crate::resolved::StageLeaf<'a>) -> Result<String> {
    match leaf {
        crate::resolved::StageLeaf::Proj(p) => {
            let projected = find_node_projection_by_pid(node, p.pid).ok_or_else(|| {
                Error::Resolution(format!("Filter target projection '{}' is not materialized on this node", p.alias()))
            })?;
            projection_to_sql(cx, projected, node)
        }
        crate::resolved::StageLeaf::Field(f) => {
            if let Some(p) = node.projections.iter().find(|p| !p.is_calculation() && p.field().map(|x| x.id == f.id).unwrap_or(false)) {
                projection_to_sql(cx, p, node)
            } else if let Some(r) = node.field_refs.get(&RefKey::Field(f.id)) {
                ref_to_sql_any(cx, r, node)
            } else {
                Err(Error::Resolution(format!("Filter field '{}' is not available on this node", f.name)))
            }
        }
    }
}

fn render_stage_tree_on_node<'a>(
    cx: &Ctx<'_, 'a>,
    node: &Node<'a>,
    tree: &crate::resolved::StageTree<'a>,
) -> Result<Option<String>> {
    match tree {
        crate::resolved::StageTree::Group(op, kids) => {
            let mut parts = Vec::new();
            for k in kids {
                if let Some(s) = render_stage_tree_on_node(cx, node, k)? {
                    parts.push(s);
                }
            }
            if parts.is_empty() {
                Ok(None)
            } else if parts.len() == 1 {
                Ok(Some(parts.remove(0)))
            } else {
                Ok(Some(format!("({})", parts.join(&format!(" {} ", op.to_uppercase())))))
            }
        }
        crate::resolved::StageTree::Leaf(sf) => {
            let lhs_sql = stage_leaf_sql_on_node(cx, node, &sf.target)?;
            let dt = stage_leaf_data_type(&sf.target);
            let other_sqls: Vec<String> = sf
                .others
                .iter()
                .map(|o| stage_leaf_sql_on_node(cx, node, o))
                .collect::<Result<_>>()?;
            render_stage_predicate(&cx.graph.dialect, &lhs_sql, dt, &sf.def, &other_sqls).map(Some)
        }
    }
}

/// Renders Stage-3 post-window filters against the quoted output column aliases of `root`.
pub fn render_stage3_where(graph: &Graph, q: &ResolvedQuery) -> Result<Vec<String>> {
    let root = &graph.nodes[graph.root()];
    let mut out = Vec::new();
    for tree in &q.stage3_filters {
        if let Some(s) = render_stage3_tree(graph, root, tree)? {
            out.push(s);
        }
    }
    Ok(out)
}

fn stage3_leaf_col(graph: &Graph, root: &Node, leaf: &crate::resolved::StageLeaf) -> Result<String> {
    let alias = match leaf {
        crate::resolved::StageLeaf::Proj(p) => find_node_projection_by_pid(root, p.pid)
            .map(|x| x.alias.clone())
            .unwrap_or_else(|| p.alias()),
        crate::resolved::StageLeaf::Field(f) => root
            .projections
            .iter()
            .find(|x| !x.is_calculation() && x.field().map(|xf| xf.id == f.id).unwrap_or(false))
            .map(|x| x.alias.clone())
            .ok_or_else(|| Error::Resolution(format!("Stage-3 filter field '{}' is not projected by the query", f.name)))?,
    };
    Ok(graph.dialect.quote(&alias)?)
}

fn render_stage3_tree(graph: &Graph, root: &Node, tree: &crate::resolved::StageTree) -> Result<Option<String>> {
    match tree {
        crate::resolved::StageTree::Group(op, kids) => {
            let mut parts = Vec::new();
            for k in kids {
                if let Some(s) = render_stage3_tree(graph, root, k)? {
                    parts.push(s);
                }
            }
            if parts.is_empty() {
                Ok(None)
            } else if parts.len() == 1 {
                Ok(Some(parts.remove(0)))
            } else {
                Ok(Some(format!("({})", parts.join(&format!(" {} ", op.to_uppercase())))))
            }
        }
        crate::resolved::StageTree::Leaf(sf) => {
            let lhs = stage3_leaf_col(graph, root, &sf.target)?;
            let dt = stage_leaf_data_type(&sf.target);
            let others: Vec<String> = sf.others.iter().map(|o| stage3_leaf_col(graph, root, o)).collect::<Result<_>>()?;
            render_stage_predicate(&graph.dialect, &lhs, dt, &sf.def, &others).map(Some)
        }
    }
}

/// Renders Stage-3 outer ORDER BY clauses referencing quoted output column aliases of `root`.
pub fn render_stage3_order_by(graph: &Graph, q: &ResolvedQuery) -> Result<Vec<String>> {
    let root = &graph.nodes[graph.root()];
    let mut out = Vec::new();
    if !q.def.order_by.is_empty() {
        for ob in &q.def.order_by {
            if let Some(p) = find_node_projection_by_ref(root, &ob.projection_ref) {
                let col = graph.dialect.quote(&p.alias)?;
                if let Some(nulls) = ob.nulls {
                    out.push(graph.dialect.order_by_nulls(&col, ob.dir.sql(), nulls == zsql_spec::NullsOrder::First)?);
                } else {
                    out.push(format!("{col} {}", ob.dir.sql()));
                }
            }
        }
    } else {
        for p in root.projections.iter().filter(|p| p.proj.def.order_by.is_some()) {
            let col = graph.dialect.quote(&p.alias)?;
            let dir = p.proj.def.order_by.unwrap().sql();
            if let Some(nulls) = p.proj.order_by_nulls {
                out.push(graph.dialect.order_by_nulls(&col, dir, nulls == zsql_spec::NullsOrder::First)?);
            } else {
                out.push(format!("{col} {dir}"));
            }
        }
    }
    Ok(out)
}

fn render_stage_predicate(
    d: &zsql_dialect::Dialect,
    lhs_sql: &str,
    dt: Option<DataType>,
    f: &zsql_spec::Filter,
    other_sqls: &[String],
) -> Result<String> {
    use Predicate::*;
    let is_string = dt == Some(DataType::String);
    let is_date = matches!(dt, Some(DataType::Date | DataType::DateTime));
    let lower_if_str = |expr: &str| -> Result<String> {
        if is_string {
            Ok(d.lower_case(expr)?)
        } else {
            Ok(expr.to_string())
        }
    };
    if !other_sqls.is_empty() {
        let lhs = as_comparand(&lower_if_str(lhs_sql)?);
        let rhs = as_comparand(&lower_if_str(&other_sqls[0])?);
        let not = |s: String| format!("NOT ({s})");
        return Ok(match f.predicate {
            Between => {
                let end = as_comparand(&lower_if_str(other_sqls.get(1).map(String::as_str).unwrap_or(""))?);
                format!("{lhs} BETWEEN {rhs} AND {end}")
            }
            Contains => d.string_contains(&lhs, &rhs)?,
            StartsWith => d.string_starts_with(&lhs, &rhs)?,
            EndsWith => d.string_ends_with(&lhs, &rhs)?,
            DoesNotContain => not(d.string_contains(&lhs, &rhs)?),
            DoesNotStartWith => not(d.string_starts_with(&lhs, &rhs)?),
            DoesNotEndWith => not(d.string_ends_with(&lhs, &rhs)?),
            _ => {
                let op = predicate_op(f.predicate)
                    .ok_or_else(|| Error::Resolution(format!("Unsupported comparison predicate {}", f.predicate.name())))?;
                format!("{lhs} {op} {rhs}")
            }
        });
    }

    let val = f.filter_value.as_deref().unwrap_or("");
    let val_end = f.filter_value_end.as_deref().unwrap_or("");
    if is_date && !matches!(f.predicate, InList | ExcludeList | IsNull | IsNotNull) {
        let synth = zsql_semantic::Field::dimension(
            0,
            "__stage_date".into(),
            "__stage_date".into(),
            dt,
        );
        return dates::filter_sql(d, &synth, lhs_sql, f.predicate, val, f.filter_value_end.as_deref(), None)
            .map_err(Error::Resolution);
    }
    let lit_scalar = |v: &str| -> Result<String> {
        if is_date {
            let clean = v.trim().trim_matches(|c| c == '\'' || c == '"');
            if dt == Some(DataType::DateTime) {
                Ok(d.timestamp_literal(clean)?)
            } else {
                Ok(d.date_literal(clean)?)
            }
        } else if is_string {
            Ok(d.string_lit(&v.trim().to_lowercase())?)
        } else {
            bare_lit(d, v)
        }
    };
    Ok(match f.predicate {
        Equals | DoesNotEqual | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo => {
            let lhs = as_comparand(&lower_if_str(lhs_sql)?);
            let op = predicate_op(f.predicate).unwrap();
            format!("{lhs} {op} {}", lit_scalar(val)?)
        }
        Between => {
            let lhs = as_comparand(lhs_sql);
            format!("{lhs} BETWEEN {} AND {}", lit_scalar(val)?, lit_scalar(val_end)?)
        }
        InList | ExcludeList => {
            let lhs = as_comparand(&lower_if_str(lhs_sql)?);
            let op = if f.predicate == InList { "IN" } else { "NOT IN" };
            let items: Vec<String> = split_list(val).into_iter().map(|i| lit_scalar(&i)).collect::<Result<_>>()?;
            format!("{lhs} {op} ({})", items.join(", "))
        }
        IsNull => format!("{} IS NULL", as_comparand(lhs_sql)),
        IsNotNull => format!("{} IS NOT NULL", as_comparand(lhs_sql)),
        Keyword => {
            let lhs = as_comparand(&lower_if_str(lhs_sql)?);
            let parts: Vec<String> = val
                .split(',')
                .map(|v| Ok(format!("{lhs} LIKE {}", d.string_lit(&format!("%{}%", v.trim().to_lowercase()))?)))
                .collect::<Result<_>>()?;
            format!("({})", parts.join(" OR "))
        }
        StartsWith | Contains | EndsWith | DoesNotStartWith | DoesNotContain | DoesNotEndWith => {
            let lhs = as_comparand(&lower_if_str(lhs_sql)?);
            let v = val.trim().to_lowercase();
            let pat = match f.predicate {
                StartsWith | DoesNotStartWith => format!("{v}%"),
                EndsWith | DoesNotEndWith => format!("%{v}"),
                _ => format!("%{v}%"),
            };
            let op = if matches!(f.predicate, StartsWith | Contains | EndsWith) { "LIKE" } else { "NOT LIKE" };
            format!("{lhs} {op} {}", d.string_lit(&pat)?)
        }
        other => return Err(Error::Resolution(format!("Unsupported filter predicate: {}", other.name()))),
    })
}
