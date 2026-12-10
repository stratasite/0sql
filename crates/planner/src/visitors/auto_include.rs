//! Rule 4c isolated 2-stage auto-`include: E` visitor.
//!
//! Each `AutoIncludeSpec` produced by `decompose.rs` (e.g.
//! `count(distinct case when [Net Paid] > 100 then [Customer ID] end)`)
//! runs an isolated inner sub-graph at `query_dims ∪ E` (with query dimension
//! filters plus any extracted top-level pure-dimension `AND` conjuncts pushed
//! to inner `WHERE`), wraps it in a private grouping `re_agg` `Merge` node
//! computing the outer aggregate at `query_dims`, and connects that `re_agg`
//! to the main query graph without ever forcing `GROUP BY` or `max(...)` onto
//! sibling measures.

use crate::dag::{Entity, ExtraWhereClause, Graph, Node, NodeId, NodeKind, RefKey, Reference};
use crate::decompose::AutoIncludeSpec;
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::resolver::{self, Options};
use crate::universe::Universes;
use crate::visitors::grain::create_merge_node;
use crate::{Error, Result};
use std::rc::Rc;
use zsql_dialect::Dialects;
use zsql_semantic::{Field, FieldKind, SemanticModel};
use zsql_spec::DecoratorKind;

pub fn run<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    specs: &[AutoIncludeSpec],
) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    for spec in specs {
        apply_one(graph, semantic, universes, dialects, q, spec)?;
    }
    Ok(())
}

fn apply_one<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    spec: &AutoIncludeSpec,
) -> Result<()> {
    // Locate the aggregation node(s) holding the placeholder `synmsr:lod_...`.
    let holder_nodes: Vec<NodeId> = graph
        .live()
        .filter(|n| {
            n.kind == NodeKind::Aggregation
                && n.projections.iter().any(|p| p.field().map(|f| f.id == spec.field_id).unwrap_or(false))
        })
        .map(|n| n.id)
        .collect();

    // Find the placeholder projection record (on the query if whole-calc, or on a holder node if compound).
    let placeholder_proj: Option<Rc<ResolvedProjection<'a>>> = q
        .projections
        .iter()
        .find(|p| p.field_id() == Some(spec.field_id))
        .cloned()
        .or_else(|| {
            holder_nodes.iter().find_map(|&nid| {
                graph.nodes[nid]
                    .projections
                    .iter()
                    .find(|p| p.field().map(|f| f.id == spec.field_id).unwrap_or(false))
                    .map(|p| p.proj.clone())
            })
        });

    let Some(placeholder) = placeholder_proj else {
        return Ok(());
    };

    // Outer query dimensions (reusing the exact Rc<ResolvedProjection> so pids and column_keys match).
    let outer_dims: Vec<Rc<ResolvedProjection<'a>>> =
        q.projections.iter().filter(|p| p.is_dimension() && !p.is_carried()).cloned().collect();

    // Build inner sub-query projections: outer_dims ∪ entity_dims (E) ∪ inner_measures.
    let mut sub_projs: Vec<Rc<ResolvedProjection<'a>>> = outer_dims.clone();
    let mut next_ord = sub_projs.iter().filter_map(|p| p.def.ordinal).max().map(|m| m + 1).unwrap_or(0);

    for uid in &spec.include_dim_uids {
        let Some(d) = semantic.field_by_uid(uid, Some(FieldKind::Dimension)) else {
            return Err(Error::Resolution(format!(
                "Calculation \"{}\" references unknown entity dimension '{uid}'.",
                spec.calc_alias
            )));
        };
        let already_plain = outer_dims.iter().any(|p| {
            !p.is_calculation() && p.field_id() == Some(d.id) && p.def.decorators.is_empty()
        });
        if !already_plain {
            let mut rp = ResolvedProjection::for_field(d);
            rp.def.ordinal = Some(next_ord);
            next_ord += 1;
            sub_projs.push(Rc::new(rp));
        }
    }

    for uid in &spec.measure_uids {
        let Some(m) = semantic.field_by_uid(uid, Some(FieldKind::Measure)) else {
            return Err(Error::Resolution(format!(
                "Calculation \"{}\" references unknown measure '{uid}'.",
                spec.calc_alias
            )));
        };
        if !sub_projs.iter().any(|p| !p.is_calculation() && p.field_id() == Some(m.id)) {
            let mut rp = ResolvedProjection::for_field(m);
            rp.def.ordinal = Some(next_ord);
            next_ord += 1;
            sub_projs.push(Rc::new(rp));
        }
    }

    // Carry query-level dimension filters into the inner sub-query, intersected
    // or overridden by any projection-scoped slice filters on the placeholder.
    let q_dim_filters: Vec<Rc<ResolvedFilter<'a>>> = q.filters.iter().filter(|f| f.is_dimension()).cloned().collect();
    let q_dim_fids: Vec<usize> = q_dim_filters.iter().map(|f| f.fid).collect();
    let q_dim_tree = prune_filled_tree(&q.tree, &q_dim_fids)
        .unwrap_or_else(|| FilledTree::Group("and".into(), q_dim_fids.iter().map(|&fid| FilledTree::Leaf(fid)).collect()));
    let (sub_filters, sub_tree, slice_extra_where) = match crate::visitors::segmentation::component_filters(&placeholder) {
        Some(sf) => {
            let q_dim_w: Vec<crate::dag::Filtered<'a>> = q_dim_filters.into_iter().map(crate::dag::Filtered::new).collect();
            let (eff_w, eff_tree, eff_ew) =
                crate::visitors::segment_fork::build_effective_slice_filters(&q_dim_w, &q_dim_tree, &sf);
            let fs: Vec<Rc<ResolvedFilter<'a>>> = eff_w.into_iter().map(|f| f.filter).collect();
            let tr = eff_tree.unwrap_or_else(|| FilledTree::Group("and".into(), vec![]));
            (fs, tr, eff_ew)
        }
        None => (q_dim_filters, q_dim_tree, vec![]),
    };

    // Resolve extra WHERE clauses extracted from top-level pure-dim AND conjuncts.
    let mut extra_clauses: Vec<ExtraWhereClause<'a>> = slice_extra_where;
    let mut extra_req_dims: Vec<&'a Field> = extra_clauses
        .iter()
        .flat_map(|ew| ew.fields.iter().copied())
        .collect();
    for ew in &spec.extra_where {
        let mut fields = Vec::new();
        for uid in &ew.dimension_uids {
            let Some(f) = semantic.field_by_uid(uid, Some(FieldKind::Dimension)) else {
                return Err(Error::Resolution(format!(
                    "Calculation \"{}\" references unknown filter dimension '{uid}'.",
                    spec.calc_alias
                )));
            };
            if !fields.iter().any(|x: &&Field| x.id == f.id) {
                fields.push(f);
            }
            if !extra_req_dims.iter().any(|x| x.id == f.id) {
                extra_req_dims.push(f);
            }
        }
        extra_clauses.push(ExtraWhereClause { sql: ew.sql.clone(), fields });
    }

    let sub_name = format!("{}-lod-{}", q.def.name.clone().unwrap_or_default(), spec.calc_alias);
    let sub = ResolvedQuery {
        def: zsql_spec::Query::planner_sub(sub_name),
        projections: sub_projs,
        filters: sub_filters,
        hints: q.hints.clone(),
        tree: sub_tree,
        extras: Default::default(),
        internal: Default::default(),
        segments: vec![],
        stage1_alias_filters: vec![],
        stage2_filters: vec![],
        stage3_filters: vec![],
    };

    let opts = Options {
        datasource: Some(graph.datasource),
        required_dims: extra_req_dims,
        segment_keys: false,
        ..Default::default()
    };
    let mut sub_graph = resolver::resolve_with(semantic, universes, dialects, &sub, &opts)?;

    // Push extracted pure-dim WHERE clauses into every inner Query/Aggregation node
    // and refresh subtrees so the referenced dimension tables are joined.
    if !extra_clauses.is_empty() {
        let sub_ids: Vec<NodeId> = sub_graph
            .live()
            .filter(|n| matches!(n.kind, NodeKind::Aggregation | NodeKind::Query))
            .map(|n| n.id)
            .collect();
        for sid in sub_ids {
            sub_graph.nodes[sid].extra_where.extend(extra_clauses.clone());
            resolver::set_subtrees(&mut sub_graph, sid, semantic, &sub)?;
        }
    }

    // Run grain-shaping visitors inside the isolated sub-graph.
    crate::visitors::complex_measure::run(&mut sub_graph, semantic, universes, dialects, &sub)?;
    crate::visitors::exclusion::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::inclusion::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::snapshot::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::top_n::run(&mut sub_graph, semantic, universes, dialects, &sub)?;

    // Mark inner nodes so outer visitors don't treat them as main-query fact nodes.
    let inner_ids: Vec<NodeId> = sub_graph.live().map(|n| n.id).collect();
    for nid in inner_ids {
        if sub_graph.nodes[nid].purpose.is_none() {
            sub_graph.nodes[nid].purpose = Some("lod_include_inner");
        }
    }

    let inner_root = graph.import(sub_graph);

    // Remove placeholder from its temporary aggregation host node(s).
    for &hid in &holder_nodes {
        let pids: Vec<usize> = graph.nodes[hid]
            .projections
            .iter()
            .filter(|p| p.field().map(|f| f.id == spec.field_id).unwrap_or(false))
            .map(|p| p.proj.pid)
            .collect();
        for pid in pids {
            graph.nodes[hid].delete_projection(pid);
        }
        let still_has_measures = graph.nodes[hid].projections.iter().any(|p| p.is_measure())
            || graph.nodes[hid].filters.iter().any(|f| f.is_measure());
        if !still_has_measures {
            graph.destroy_node(hid);
        }
    }

    // Build the private grouping `re_agg` Merge node over `inner_root`.
    let outer_dim_fields: Vec<&'a Field> = spec
        .outer_dim_uids
        .iter()
        .filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension)))
        .collect();
    let outer_msr_fields: Vec<&'a Field> = spec
        .outer_measure_uids
        .iter()
        .filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure)))
        .collect();

    // Check if this single 4c whole-calc is the ONLY thing the query computes
    // (no remaining live non-inner nodes, no other calculations/measure filters/decorators).
    let has_other_live = graph.live().any(|n| {
        n.id != inner_root
            && n.purpose != Some("lod_include_inner")
            && !is_ancestor(graph, n.id, inner_root)
    });
    let is_whole_query_proj = q.projections.iter().any(|p| p.pid == placeholder.pid);
    let has_outer_postagg = q.projections.iter().any(|p| p.is_calculation() && !p.is_dimension());
    let has_measure_filter = q.filters.iter().any(|f| f.is_measure());
    let has_post_decorator = q.projections.iter().any(|p| {
        p.def
            .decorators
            .iter()
            .any(|d| matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize))
    });
    let direct_root = !has_other_live && is_whole_query_proj && !has_outer_postagg && !has_measure_filter && !has_post_decorator;

    if direct_root {
        let mut re_agg_calc = ResolvedProjection::for_calc(
            spec.outer_sql.clone(),
            placeholder.alias(),
            placeholder.def.ordinal,
            outer_msr_fields,
            outer_dim_fields,
        );
        re_agg_calc.def.order_by = placeholder.def.order_by;
        re_agg_calc.def.hidden = placeholder.def.hidden;
        re_agg_calc.set_source(Some(placeholder.clone()));
        let re_agg_calc = Rc::new(re_agg_calc);

        // Preserve original projection order on the root node.
        let mut projs: Vec<Rc<ResolvedProjection<'a>>> = Vec::new();
        for p in &q.projections {
            if p.pid == placeholder.pid {
                projs.push(re_agg_calc.clone());
            } else if p.is_dimension() && !p.is_carried() {
                projs.push(p.clone());
            }
        }
        let mut re_agg = Node::merge(projs, vec![], graph.dialect.final_pass_measure_join_type().to_string());
        re_agg.should_group_by = Some(!outer_dims.is_empty());
        re_agg.purpose = Some("lod_include");
        let re_agg_id = graph.add_node(re_agg);
        graph.add_edge(inner_root, re_agg_id);
        return Ok(());
    }

    // Otherwise attach `re_agg` as an input to the non-grouping root Merge.
    let re_agg_calc = Rc::new(ResolvedProjection::for_calc(
        spec.outer_sql.clone(),
        spec.field_name.clone(),
        placeholder.def.ordinal,
        outer_msr_fields,
        outer_dim_fields,
    ));
    let mut re_agg_projs = outer_dims.clone();
    re_agg_projs.push(re_agg_calc.clone());

    let mut re_agg = Node::merge(re_agg_projs, vec![], graph.dialect.final_pass_measure_join_type().to_string());
    re_agg.should_group_by = Some(!outer_dims.is_empty());
    re_agg.purpose = Some("lod_include");
    let re_agg_id = graph.add_node(re_agg);
    graph.add_edge(inner_root, re_agg_id);

    // Ensure the main graph has a root Merge node.
    let existing_root = graph
        .live()
        .find(|n| n.is_root() && n.id != re_agg_id)
        .map(|n| n.id);
    let root = match existing_root {
        Some(r) if graph.nodes[r].is_merge() => r,
        Some(r) => {
            let merge = create_merge_node(graph, q);
            graph.add_edge(r, merge);
            merge
        }
        None => create_merge_node(graph, q),
    };
    graph.add_edge(re_agg_id, root);

    // Wire references on `root` so both direct projections and PostAgg formulas
    // reading `spec.field_id` read `re_agg_calc` from `re_agg_id`.
    let node_ref = Reference::Node { entity: Entity::Proj(re_agg_calc), node: re_agg_id };
    graph.nodes[root].field_refs.insert(RefKey::Field(spec.field_id), node_ref.clone());
    let matching_pids: Vec<usize> = graph.nodes[root]
        .projections
        .iter()
        .filter(|p| p.field().map(|f| f.id == spec.field_id).unwrap_or(false))
        .map(|p| p.proj.pid)
        .collect();
    for pid in matching_pids {
        graph.nodes[root].field_refs.insert(RefKey::Proj(pid), node_ref.clone());
    }
    Ok(())
}

fn is_ancestor(graph: &Graph, candidate: NodeId, target: NodeId) -> bool {
    let mut stack = graph.nodes[target].inputs.clone();
    let mut seen = Vec::new();
    while let Some(cur) = stack.pop() {
        if cur == candidate {
            return true;
        }
        if !seen.contains(&cur) {
            seen.push(cur);
            stack.extend(graph.nodes[cur].inputs.iter().copied());
        }
    }
    false
}

fn prune_filled_tree(tree: &FilledTree, keep_fids: &[usize]) -> Option<FilledTree> {
    match tree {
        FilledTree::Leaf(fid) => keep_fids.contains(fid).then_some(FilledTree::Leaf(*fid)),
        FilledTree::Group(op, kids) => {
            let kept: Vec<FilledTree> = kids.iter().filter_map(|k| prune_filled_tree(k, keep_fids)).collect();
            if kept.is_empty() { None } else { Some(FilledTree::Group(op.clone(), kept)) }
        }
    }
}
