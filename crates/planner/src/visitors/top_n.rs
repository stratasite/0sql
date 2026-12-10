//! Rails `TopNVisitor`: a top-n filter becomes a ranking node joined onto
//! the filtered node by the ranked dimension, limited to n rows.

use crate::dag::{Graph, NodeId, NodeKind, Strategy, StrategyKind};
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::resolver::{self, Options};
use crate::universe::Universes;
use crate::visitors::grain::create_agg_node;
use crate::{Error, Result};
use std::rc::Rc;
use zsql_dialect::Dialects;
use zsql_semantic::{FieldKind, Predicate, SemanticModel};
use zsql_spec::OrderBy;

pub fn run<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
) -> Result<()> {
    for id in graph.post_order() {
        let n = &graph.nodes[id];
        if n.removed || n.kind == NodeKind::Merge || !n.filters.iter().any(|f| f.predicate == Predicate::TopN) {
            continue;
        }
        let top_filters: Vec<Rc<ResolvedFilter<'a>>> =
            graph.nodes[id].filters.iter().filter(|f| f.predicate == Predicate::TopN).map(|f| f.filter.clone()).collect();
        for f in top_filters {
            create_top_n_segmentation(graph, id, semantic, universes, dialects, q, &f)?;
        }
    }
    Ok(())
}

fn create_top_n_segmentation<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    top: &Rc<ResolvedFilter<'a>>,
) -> Result<()> {
    let filters: Vec<Rc<ResolvedFilter<'a>>> =
        graph.nodes[id].filters.iter().filter(|f| f.predicate != Predicate::TopN).map(|f| f.filter.clone()).collect();
    let filter_fids: Vec<usize> = filters.iter().map(|f| f.fid).collect();
    let measure = top.def.top_n_measure.as_ref().and_then(|u| semantic.field_by_uid(u, Some(FieldKind::Measure)));
    let dimension = top.field;

    let existing = graph
        .live()
        .find(|n| {
            n.purpose == Some("strategy")
                && n.projections.iter().find(|p| p.is_dimension()).and_then(|p| p.field()).map(|f| f.id == dimension.id).unwrap_or(false)
                && (measure.is_none()
                    || n.projections
                        .iter()
                        .find(|p| p.is_measure())
                        .and_then(|p| p.field())
                        .map(|f| Some(f.id) == measure.map(|m| m.id))
                        .unwrap_or(false))
                && n.filters.len() == filters.len()
                && n.filters.iter().all(|f| filter_fids.contains(&f.fid()))
        })
        .map(|n| n.id);

    let top_node = match existing {
        Some(n) => n,
        None => match measure {
            Some(m) => build_via_sub_graph(graph, id, semantic, universes, dialects, q, dimension, m)?,
            None => build_count_node(graph, semantic, q, id, dimension, filters)?,
        },
    };
    let limit = top.def.filter_value.clone();
    graph.nodes[top_node].should_order_by = Some(limit.is_some());
    graph.add_strategy_edge(Strategy { node: top_node, kind: StrategyKind::SegmentByJoinKeys { limit } }, id);
    graph.nodes[id].delete_filter(top.fid);
    if let Some(tree) = graph.nodes[id].filter_tree.take() {
        let kept: Vec<usize> = graph.nodes[id].filters.iter().map(|f| f.fid()).collect();
        graph.nodes[id].filter_tree = crate::visitors::segment_fork::prune_filled_tree(&tree, &kept)
            .or_else(|| Some(FilledTree::Group("and".into(), vec![])));
    }
    Ok(())
}

/// The ranking as a sub-plan, so the resolver picks the measure's fact table.
#[allow(clippy::too_many_arguments)]
fn build_via_sub_graph<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    dimension: &'a zsql_semantic::Field,
    measure: &'a zsql_semantic::Field,
) -> Result<NodeId> {
    let mut dim = ResolvedProjection::for_field(dimension);
    dim.def.ordinal = Some(0);
    let mut msr = ResolvedProjection::for_field(measure);
    msr.def.ordinal = Some(1);
    msr.def.order_by = Some(OrderBy::Desc);
    let is_slice = graph.nodes[id].filter_tree.is_some() || !graph.nodes[id].extra_where.is_empty();
    let (filters, tree, extra_where) = if is_slice {
        let fs: Vec<Rc<ResolvedFilter<'a>>> = graph.nodes[id]
            .filters
            .iter()
            .filter(|f| f.predicate != Predicate::TopN && f.is_dimension())
            .map(|f| f.filter.clone())
            .collect();
        let kept_fids: Vec<usize> = fs.iter().map(|f| f.fid).collect();
        let tr = graph.nodes[id]
            .filter_tree
            .as_ref()
            .and_then(|t| crate::visitors::segment_fork::prune_filled_tree(t, &kept_fids))
            .unwrap_or_else(|| FilledTree::Group("and".into(), kept_fids.iter().copied().map(FilledTree::Leaf).collect()));
        (fs, tr, graph.nodes[id].extra_where.clone())
    } else {
        let fs: Vec<Rc<ResolvedFilter<'a>>> =
            q.filters.iter().filter(|f| f.def.predicate != Predicate::TopN && f.is_dimension()).cloned().collect();
        let tr = FilledTree::Group("and".into(), fs.iter().map(|f| FilledTree::Leaf(f.fid)).collect());
        (fs, tr, vec![])
    };
    let sub = ResolvedQuery {
        def: zsql_spec::Query::planner_sub(format!("{}-top_n", q.def.name.clone().unwrap_or_default())),
        projections: vec![Rc::new(dim), Rc::new(msr)],
        filters,
        hints: vec![],
        tree,
        extras: Default::default(),
        internal: Default::default(),
        segments: vec![],
    };
    let opts = Options { auto_level_dims: true, datasource: Some(graph.datasource), ..Default::default() };
    let mut sub_graph = resolver::resolve_with(semantic, universes, dialects, &sub, &opts)?;
    sub_graph.dialect = graph.dialect.clone();
    if !extra_where.is_empty() {
        for sub_id in sub_graph.post_order() {
            if sub_graph.nodes[sub_id].kind == NodeKind::Aggregation {
                sub_graph.nodes[sub_id].extra_where.extend(extra_where.clone());
                crate::resolver::set_subtrees(&mut sub_graph, sub_id, semantic, &sub)?;
            }
        }
    }
    crate::visitors::complex_measure::run(&mut sub_graph, semantic, universes, dialects, &sub)?;
    // A snapshot measure ranks by the same as-of date the query reads it
    // at, as a segment's sub-plan does; summed over every snapshot, the
    // ranking picked brands by their history, not their stock.
    crate::visitors::snapshot::run(&mut sub_graph, semantic, &sub)?;
    let root = graph.import(sub_graph);
    graph.nodes[root].purpose = Some("strategy");
    graph.nodes[root].should_order_by = Some(true);
    Ok(root)
}

/// Rank by row count when no measure is named.
fn build_count_node<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    id: NodeId,
    dimension: &'a zsql_semantic::Field,
    filters: Vec<Rc<ResolvedFilter<'a>>>,
) -> Result<NodeId> {
    let seated = q.static_calc(semantic, "row_count_measure", "count(*)");
    // The ranking node's own count: no output of the query.
    q.mark_internal(seated.pid);
    let mut calc = (*seated).clone_shallow();
    calc.def.order_by = Some(OrderBy::Desc);
    calc.def.ordinal = Some(1);
    let base = graph.nodes[id].universe.clone().ok_or_else(|| Error::Resolution("top-n on a node without a universe".into()))?;
    let projections = vec![Rc::new(ResolvedProjection::for_field(dimension)), Rc::new(calc)];
    let kept_fids: Vec<usize> = filters.iter().map(|f| f.fid).collect();
    let top = create_agg_node(graph, semantic, q, base, projections, filters)?;
    if graph.nodes[id].filter_tree.is_some() || !graph.nodes[id].extra_where.is_empty() {
        graph.nodes[top].filter_tree =
            graph.nodes[id].filter_tree.as_ref().and_then(|t| crate::visitors::segment_fork::prune_filled_tree(t, &kept_fids));
        graph.nodes[top].extra_where = graph.nodes[id].extra_where.clone();
        crate::resolver::set_subtrees(graph, top, semantic, q)?;
    }
    graph.nodes[top].purpose = Some("strategy");
    Ok(top)
}
