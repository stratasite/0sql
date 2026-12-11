//! Rails `TopNVisitor` extended for §8.2:
//! - Global `top_n` (`partition_by: []`, `direction: "desc"`, `with_ties: false`,
//!   semantic measure or row count): keeps the exact `ORDER BY ... LIMIT N` sub-plan,
//!   emitting dialect `nulls_last` on nullable measures so NULL values never take
//!   top slots on Postgres/DuckDB/Snowflake.
//! - Partitioned / Bottom-N / `with_ties` / calc-ranked `top_n`: ranks at exact grain
//!   `partition_by ∪ {field}` in an isolated sub-plan wrapped with a `RankFilter`
//!   (`ROW_NUMBER()` with deterministic `<field> ASC` tiebreak, or `RANK()` when
//!   `with_ties: true`), joined back via Phase 0's two-equality NULL-safe `ON` clause.

use crate::dag::{Graph, Node, NodeId, NodeKind, RankFilter, Strategy, StrategyKind};
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::resolver::{self, Options};
use crate::universe::Universes;
use crate::visitors::grain::create_agg_node;
use crate::{Error, Result};
use std::rc::Rc;
use zsql_dialect::Dialects;
use zsql_semantic::{Field, FieldKind, Predicate, SemanticModel};
use zsql_spec::{NullsOrder, OrderBy};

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
    if top.def.is_extended_top_n() {
        return create_extended_top_n(graph, id, semantic, universes, dialects, q, top);
    }

    let filters: Vec<Rc<ResolvedFilter<'a>>> =
        graph.nodes[id].filters.iter().filter(|f| f.predicate != Predicate::TopN).map(|f| f.filter.clone()).collect();
    let filter_fids: Vec<usize> = filters.iter().map(|f| f.fid).collect();
    let measure = top.def.top_n_measure.as_ref().and_then(|u| semantic.field_by_uid(u, Some(FieldKind::Measure)));
    let dimension = top.field;

    let existing = graph
        .live()
        .find(|n| {
            n.purpose == Some("strategy")
                && n.rank_filter.is_none()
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

/// Partitioned / Bottom-N / tie-aware / calc-ranked `top_n` (§8.2):
/// ranks at exact grain `partition_by ∪ {field}` in an inner CTE, wraps it
/// in a `RankFilter` (`ROW_NUMBER()` with deterministic `<field> ASC` tiebreak,
/// or `RANK()` for `with_ties: true`), and joins back via NULL-safe `ON`.
fn create_extended_top_n<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    top: &Rc<ResolvedFilter<'a>>,
) -> Result<()> {
    let dimension = top.field;
    let limit = top
        .def
        .filter_value
        .clone()
        .ok_or_else(|| Error::Resolution(format!("top_n on {} requires a numeric limit", dimension.name)))?;
    let direction = top.def.top_n_direction.unwrap_or(OrderBy::Desc);
    let with_ties = top.def.top_n_with_ties;

    let mut sub_projs: Vec<Rc<ResolvedProjection<'a>>> = Vec::new();
    let mut part_pids: Vec<usize> = Vec::new();
    let mut ord = 0i64;
    for uid in &top.def.partition_by {
        let df = semantic.field_by_uid(uid, Some(FieldKind::Dimension)).ok_or_else(|| {
            Error::Resolution(format!("top_n partition_by dimension '{uid}' not found"))
        })?;
        let mut dp = ResolvedProjection::for_field(df);
        dp.def.ordinal = Some(ord);
        ord += 1;
        let rc = Rc::new(dp);
        part_pids.push(rc.pid);
        sub_projs.push(rc);
    }

    let mut ranked_dim = ResolvedProjection::for_field(dimension);
    ranked_dim.def.ordinal = Some(ord);
    ord += 1;
    let ranked_dim = Rc::new(ranked_dim);
    let ranked_dim_pid = ranked_dim.pid;
    sub_projs.push(ranked_dim);

    // Metric projection: semantic measure, calc projection alias (with peer aliases expanded), or `count(*)`.
    let metric_proj: Rc<ResolvedProjection<'a>> = if let Some(pref) = &top.def.top_n_measure_proj {
        let src = q
            .projections
            .iter()
            .find(|p| p.def.reference == *pref)
            .ok_or_else(|| Error::Resolution(format!("top_n_measure projection '{pref}' not found")))?;
        if src.is_calculation() {
            let mut sql = src.def.sql.clone().unwrap_or_default();
            let mut ms: Vec<&'a Field> = src.field_refs.iter().copied().filter(|f| f.is_measure()).collect();
            let mut ds: Vec<&'a Field> = src.field_refs.iter().copied().filter(|f| f.is_dimension()).collect();
            // Expand peer projection references (`[Revenue]`, `[Cost]`, nested PostAgg calcs) into semantic field refs
            // so the ranking sub-query stays self-contained even when underlying measures are also projected.
            fn expand_peer_refs<'a>(
                sql: &mut String,
                p: &ResolvedProjection<'a>,
                q: &ResolvedQuery<'a>,
                ms: &mut Vec<&'a Field>,
                ds: &mut Vec<&'a Field>,
                visited: &mut Vec<usize>,
            ) -> Result<()> {
                if visited.contains(&p.pid) {
                    return Ok(());
                }
                visited.push(p.pid);
                for alias in &p.def.projection_refs {
                    let Some(peer) = q.projections.iter().find(|x| x.pid != p.pid && x.match_alias(alias)) else {
                        continue;
                    };
                    if peer.is_calculation() {
                        let mut peer_sql = peer.def.sql.clone().unwrap_or_default();
                        for f in &peer.field_refs {
                            if f.is_measure() && !ms.iter().any(|x| x.id == f.id) {
                                ms.push(*f);
                            } else if f.is_dimension() && !ds.iter().any(|x| x.id == f.id) {
                                ds.push(*f);
                            }
                        }
                        expand_peer_refs(&mut peer_sql, peer, q, ms, ds, visited)?;
                        *sql = crate::sql::expr::entity_gsub(sql, &peer.alias(), &format!("({peer_sql})"));
                    } else if let Some(f) = peer.field {
                        if f.uid.starts_with(crate::decompose::SYNTHETIC_MEASURE)
                            && f.uid.contains("auto_")
                        {
                            return Err(Error::Resolution(format!(
                                "top_n_measure '{}' cannot rank by an auto-included multi-grain calculation in v1",
                                peer.alias()
                            )));
                        }
                        let tag = if f.is_measure() {
                            if !ms.iter().any(|x| x.id == f.id) {
                                ms.push(f);
                            }
                            "@m"
                        } else {
                            if !ds.iter().any(|x| x.id == f.id) {
                                ds.push(f);
                            }
                            "@d"
                        };
                        *sql = crate::sql::expr::entity_gsub(sql, &peer.alias(), &format!("[{}]{tag}", f.name));
                    }
                }
                Ok(())
            }
            expand_peer_refs(&mut sql, src, q, &mut ms, &mut ds, &mut Vec::new())?;
            let mut rp = ResolvedProjection::for_calc_typed(
                sql,
                src.alias(),
                Some(ord),
                ms,
                ds,
                src.def.calc_kind,
                false,
            );
            rp.def.projection_refs = vec![];
            Rc::new(rp)
        } else {
            let f = src.field.ok_or_else(|| Error::Resolution(format!("top_n_measure '{}' has no field", src.alias())))?;
            if f.uid.starts_with(crate::decompose::SYNTHETIC_MEASURE)
                && (f.uid.contains("auto_") || f.uid.contains("lod_"))
            {
                return Err(Error::Resolution(format!(
                    "top_n_measure '{}' cannot rank by an auto-included or LOD multi-grain calculation in v1",
                    src.alias()
                )));
            }
            let mut rp = ResolvedProjection::for_field(f);
            rp.def.ordinal = Some(ord);
            Rc::new(rp)
        }
    } else if let Some(u) = &top.def.top_n_measure {
        let m = semantic
            .field_by_uid(u, Some(FieldKind::Measure))
            .ok_or_else(|| Error::Resolution(format!("top_n_measure '{u}' not found")))?;
        let mut rp = ResolvedProjection::for_field(m);
        rp.def.ordinal = Some(ord);
        Rc::new(rp)
    } else {
        let seated = q.static_calc(semantic, "row_count_measure", "count(*)");
        q.mark_internal(seated.pid);
        let mut calc = (*seated).clone_shallow();
        calc.def.ordinal = Some(ord);
        Rc::new(calc)
    };
    let metric_pid = metric_proj.pid;
    sub_projs.push(metric_proj);

    let (filters, tree, extra_where) = slice_or_query_dim_filters(graph, id, q);
    let inner_root = if top.def.top_n_measure.is_none() && top.def.top_n_measure_proj.is_none() {
        let base = graph.nodes[id].universe.clone().ok_or_else(|| Error::Resolution("top-n on a node without a universe".into()))?;
        let agg = create_agg_node(graph, semantic, q, base, sub_projs.clone(), filters.clone())?;
        if graph.nodes[id].filter_tree.is_some() || !extra_where.is_empty() {
            graph.nodes[agg].filter_tree = Some(tree);
            graph.nodes[agg].extra_where.extend(extra_where);
            crate::resolver::set_subtrees(graph, agg, semantic, q)?;
        }
        agg
    } else {
        let sub = ResolvedQuery {
            def: zsql_spec::Query::planner_sub(format!("{}-top_n", q.def.name.clone().unwrap_or_default())),
            projections: sub_projs.clone(),
            filters,
            hints: q.hints.clone(),
            tree,
            extras: Default::default(),
            internal: Default::default(),
            segments: vec![],
            stage1_alias_filters: vec![],
            stage2_filters: vec![],
            stage3_filters: vec![],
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
        crate::visitors::snapshot::run(&mut sub_graph, semantic, &sub)?;
        graph.import(sub_graph)
    };

    // Output projections of the RankFilter strategy node: ONLY the key dimensions `partition_by ∪ {ranked_dim}`.
    let key_projs: Vec<Rc<ResolvedProjection<'a>>> = sub_projs.into_iter().filter(|p| p.pid != metric_pid).collect();
    let mut rank_node = Node::merge(key_projs, vec![], "inner".to_string());
    rank_node.purpose = Some("strategy");
    rank_node.rank_filter = Some(RankFilter {
        partition_pids: part_pids,
        ranked_dim_pid,
        metric_pid,
        direction,
        with_ties,
        limit,
    });
    let rank_id = graph.add_node(rank_node);
    graph.add_edge(inner_root, rank_id);

    graph.add_strategy_edge(Strategy { node: rank_id, kind: StrategyKind::SegmentByJoinKeys { limit: None } }, id);
    graph.nodes[id].delete_filter(top.fid);
    if let Some(tree) = graph.nodes[id].filter_tree.take() {
        let kept: Vec<usize> = graph.nodes[id].filters.iter().map(|f| f.fid()).collect();
        graph.nodes[id].filter_tree = crate::visitors::segment_fork::prune_filled_tree(&tree, &kept)
            .or_else(|| Some(FilledTree::Group("and".into(), vec![])));
    }
    Ok(())
}

fn slice_or_query_dim_filters<'a>(
    graph: &Graph<'a>,
    id: NodeId,
    q: &ResolvedQuery<'a>,
) -> (Vec<Rc<ResolvedFilter<'a>>>, FilledTree, Vec<crate::dag::ExtraWhereClause<'a>>) {
    let is_slice = graph.nodes[id].filter_tree.is_some() || !graph.nodes[id].extra_where.is_empty();
    if is_slice {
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
    }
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
    dimension: &'a Field,
    measure: &'a Field,
) -> Result<NodeId> {
    let mut dim = ResolvedProjection::for_field(dimension);
    dim.def.ordinal = Some(0);
    let mut msr = ResolvedProjection::for_field(measure);
    msr.def.ordinal = Some(1);
    msr.def.order_by = Some(OrderBy::Desc);
    // Nullable measures always sort NULLs last so NULL groups never steal top-N slots (§8.2).
    msr.order_by_nulls = Some(NullsOrder::Last);
    let (filters, tree, extra_where) = slice_or_query_dim_filters(graph, id, q);
    let sub = ResolvedQuery {
        def: zsql_spec::Query::planner_sub(format!("{}-top_n", q.def.name.clone().unwrap_or_default())),
        projections: vec![Rc::new(dim), Rc::new(msr)],
        filters,
        hints: vec![],
        tree,
        extras: Default::default(),
        internal: Default::default(),
        segments: vec![],
        stage1_alias_filters: vec![],
        stage2_filters: vec![],
        stage3_filters: vec![],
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
    dimension: &'a Field,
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
