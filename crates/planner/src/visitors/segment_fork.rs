//! Unified slice-forking visitor (Rails `SegmentForkVisitor` generalized to
//! `(SliceSignature, universe)`):
//! - Measures under different segment signatures OR different projection-scoped
//!   `filters` / `override_filters` cannot share an aggregation.
//! - Measures sharing the same `(SliceSignature, universe)` (e.g. `US Revenue`
//!   + `US Margin` + `US Customers`) share ONE forked `Aggregation` CTE.
//! - A measure's node must sit on a universe that reaches both its segment keys
//!   and every dimension named by its projection-scoped filters; unreachable
//!   filter dimensions are refused clearly.
//! - Runs first, so every node later visitors (`exclusion`, `inclusion`,
//!   `snapshot`, `contribution`, `temporal`, `top_n`, `segment`, `security`)
//!   derive is born already forked.

use crate::dag::{Filtered, Graph, NodeId, NodeKind, Projected};
use crate::pruner::sort_for_max_hints_and_dims;
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::resolver::set_subtrees;
use crate::sql::expr::entity_gsub;
use crate::universe::{Base, Universes};
use crate::visitors::grain::{create_agg_node, create_merge_node, dimensionally_equivalent};
use crate::visitors::segmentation::{
    component_filters, component_links, keys_for, node_slice_signature, signature, slice_signature, SliceFilters, SliceSignature,
};
use crate::{Error, Result};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use zsql_semantic::{Field, Id, SemanticModel};
use zsql_spec::LinkMode;

pub fn run<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, universes: &Universes<'a>, q: &ResolvedQuery<'a>) -> Result<()> {
    // Cascade projection-scoped filters on calculations (`CalcKind::PostAgg`)
    // onto private measure clones before bucketing child aggregation nodes.
    cascade_filtered_calculations(graph, q)?;

    for id in graph.post_order() {
        if graph.nodes[id].removed || graph.nodes[id].kind != NodeKind::Aggregation {
            continue;
        }
        adopt_calculation_links(graph, id, q)?;
        let Some(buckets) = bucket_measures(graph, id, semantic, universes, q)? else { continue };
        let mut order: Vec<usize> = (0..buckets.len()).collect();
        order.sort_by_cached_key(|i| {
            let (sig, uni, _) = &buckets[*i];
            (if sig.is_empty() { 0 } else { 1 }, slice_identity(sig), uni.identity().to_string())
        });

        // Snapshot `id`'s original query-level dimension filters and tree BEFORE
        // any fork or in-place slice mutation.
        let orig_dim_filters: Vec<Filtered<'a>> =
            graph.nodes[id].filters.iter().filter(|f| f.is_dimension()).cloned().collect();
        let orig_tree: FilledTree = graph.nodes[id].filter_tree.clone().unwrap_or_else(|| q.tree.clone());

        let home = order[0];
        for i in order.iter().skip(1) {
            let (sig, uni, projs) = &buckets[*i];
            fork_measures(graph, id, semantic, q, projs, sig, uni.clone(), &orig_dim_filters, &orig_tree)?;
        }
        if order.len() > 1 {
            materialize_filter_columns(graph, id);
        }
        let (home_sig, home_universe, home_projs) = &buckets[home];
        let current = graph.nodes[id].universe.clone().expect("agg universe");
        if home_universe.root.id != current.root.id {
            rebind_universe(graph, id, semantic, q, home_universe.clone())?;
        }
        if home_sig.has_filters() {
            if let Some(sf) = home_projs.iter().find_map(component_filters) {
                apply_slice_filters_to_node(graph, id, semantic, q, &orig_dim_filters, &orig_tree, &sf)?;
            }
        }
    }
    Ok(())
}

/// Deterministic sort key for a `SliceSignature`.
fn slice_identity(sig: &SliceSignature) -> String {
    let parts: Vec<String> = sig.segments.iter().map(|(s, m)| format!("[{}, \"{}\"]", s, m.name())).collect();
    if sig.filter_key.is_empty() {
        format!("[{}]", parts.join(", "))
    } else {
        format!("[{}]|{}", parts.join(", "), sig.filter_key)
    }
}

fn rebind_universe<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    base: Arc<Base<'a>>,
) -> Result<()> {
    graph.nodes[id].projections.retain(|p| p.proj.persisted || p.field().map(|f| base.has_field(f.id)).unwrap_or(true));
    graph.nodes[id].universe = Some(base);
    set_subtrees(graph, id, semantic, q)
}

/// Rails `Dag.materialize_filter_columns` onto a node.
fn materialize_filter_columns<'a>(graph: &mut Graph<'a>, id: NodeId) {
    let fields: Vec<&'a Field> = graph.nodes[id]
        .filters
        .iter()
        .filter(|f| f.is_measure())
        .flat_map(|f| f.fields().filter(|x| x.is_measure()).collect::<Vec<_>>())
        .collect();
    for f in fields {
        let clean = graph.nodes[id].projections.iter().any(|p| {
            p.field().map(|x| x.id == f.id).unwrap_or(false) && p.decorators().is_empty() && !p.proj.is_filtered()
        });
        if !clean {
            graph.nodes[id].add_projection(Rc::new(ResolvedProjection::for_field(f)));
        }
    }
}

// ----------------------------------------- filtered calculation cascading

/// Cascades projection-scoped `filters` (and `override_filters`) declared on
/// a `CalcKind::PostAgg` calculation onto dedicated private clones of the
/// measures it reads (direct `@m` refs or peer measure aliases, intersecting or
/// overriding any existing peer filters).
fn cascade_filtered_calculations<'a>(graph: &mut Graph<'a>, q: &ResolvedQuery<'a>) -> Result<()> {
    let filtered_calcs: Vec<Rc<ResolvedProjection<'a>>> = q
        .projections
        .iter()
        .filter(|p| p.is_calculation() && p.persisted && p.is_filtered())
        .cloned()
        .collect();
    if filtered_calcs.is_empty() {
        return Ok(());
    }
    let root = graph.root();
    if !graph.nodes[root].is_merge() {
        return Ok(());
    }

    let mut private_idx = 0usize;
    for calc in filtered_calcs {
        let Some(outer_sf) = component_filters(&calc) else { continue };
        let outer_links = component_links(&calc);
        let mut new_sql = calc.def.sql.clone().unwrap_or_default();
        let mut new_proj_refs = calc.def.projection_refs.clone();
        let mut new_field_refs: Vec<&'a Field> = calc.field_refs.iter().copied().filter(|f| !f.is_measure()).collect();
        let mut replaced_any = false;
        let mut touched_unpersisted_fields: Vec<Id> = Vec::new();

        // 1. Direct measure references (`[Store Net Paid]@m`).
        for m in calc.field_refs.iter().copied().filter(|f| f.is_measure()) {
            let agg_id = find_agg_for_field(graph, m.id).ok_or_else(|| {
                Error::Resolution(format!(
                    "Filtered calculation \"{}\" references measure \"{}\", which has no aggregation node.",
                    calc.alias(),
                    m.name
                ))
            })?;
            private_idx += 1;
            let priv_alias = format!("__flt_{}_{}", calc.def.reference, private_idx);
            let clone = make_private_slice_projection(m, &priv_alias, &outer_sf, &outer_links, q.next_ordinal());
            graph.nodes[agg_id].add_projection(clone);
            new_sql = entity_gsub(&new_sql, &m.name, &format!("[{priv_alias}]"));
            new_proj_refs.push(priv_alias.to_lowercase());
            touched_unpersisted_fields.push(m.id);
            replaced_any = true;
        }

        // 2. Peer projection references (`[US Revenue]`, etc.).
        let orig_refs = calc.def.projection_refs.clone();
        for alias in orig_refs {
            let Some(peer) = q.projections.iter().find(|p| p.pid != calc.pid && p.match_alias(&alias)) else {
                continue;
            };
            if !peer.is_measure() {
                continue;
            }
            if peer.is_calculation() {
                return Err(Error::Resolution(format!(
                    "Filtered calculation \"{}\" cannot apply projection filters over computed calculation \"{}\". Apply filters directly on the underlying measures or calculations.",
                    calc.alias(),
                    peer.alias()
                )));
            }
            let Some(m) = peer.field else { continue };
            let agg_id = find_agg_for_field(graph, m.id).ok_or_else(|| {
                Error::Resolution(format!(
                    "Filtered calculation \"{}\" references \"{}\", which has no aggregation node.",
                    calc.alias(),
                    peer.alias()
                ))
            })?;
            let combined_sf = match component_filters(peer) {
                Some(peer_sf) => combine_slice_filters(&peer_sf, &outer_sf, &calc.alias())?,
                None => outer_sf.clone(),
            };
            let mut combined_links = component_links(peer);
            for l in &outer_links {
                if !combined_links.contains(l) {
                    combined_links.push(*l);
                }
            }
            private_idx += 1;
            let priv_alias = format!("__flt_{}_{}", calc.def.reference, private_idx);
            let clone = make_private_slice_projection(m, &priv_alias, &combined_sf, &combined_links, q.next_ordinal());
            graph.nodes[agg_id].add_projection(clone);
            new_sql = entity_gsub(&new_sql, &peer.alias(), &format!("[{priv_alias}]"));
            new_proj_refs.retain(|r| !r.eq_ignore_ascii_case(&alias));
            new_proj_refs.push(priv_alias.to_lowercase());
            replaced_any = true;
        }

        if replaced_any {
            let mut updated = calc.clone_shallow();
            updated.def.sql = Some(new_sql);
            updated.def.projection_refs = new_proj_refs;
            updated.def.measure_refs = vec![];
            updated.field_refs = new_field_refs.drain(..).collect();
            updated.filters = vec![];
            updated.filter_tree = None;
            updated.def.override_filters = false;
            updated.extra_where = vec![];
            updated.set_source(Some(calc.clone()));
            graph.nodes[root].replace_projection(calc.pid, Rc::new(updated));

            // Remove unpersisted unconstrained materializations that are no
            // longer needed by any remaining projection or filter on root.
            for mid in touched_unpersisted_fields {
                let still_needed = graph.nodes[root].projections.iter().any(|p| {
                    (p.field().map(|f| f.id == mid).unwrap_or(false) && !p.proj.is_filtered())
                        || (p.is_calculation() && p.proj.field_refs.iter().any(|f| f.id == mid))
                }) || graph.nodes[root].filters.iter().any(|f| f.reads(mid));
                if !still_needed {
                    let agg_ids: Vec<NodeId> = graph
                        .live()
                        .filter(|n| n.kind == NodeKind::Aggregation)
                        .map(|n| n.id)
                        .collect();
                    for aid in agg_ids {
                        let doomed: Vec<usize> = graph.nodes[aid]
                            .projections
                            .iter()
                            .filter(|p| {
                                !p.proj.persisted
                                    && !p.proj.is_filtered()
                                    && p.field().map(|f| f.id == mid).unwrap_or(false)
                            })
                            .map(|p| p.proj.pid)
                            .collect();
                        for pid in doomed {
                            graph.nodes[aid].delete_projection(pid);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn find_agg_for_field(graph: &Graph, field_id: Id) -> Option<NodeId> {
    graph
        .live()
        .find(|n| {
            n.kind == NodeKind::Aggregation
                && n.purpose.is_none()
                && n.universe.as_ref().map(|u| u.has_field(field_id)).unwrap_or(false)
        })
        .map(|n| n.id)
}

fn make_private_slice_projection<'a>(
    field: &'a Field,
    alias: &str,
    sf: &SliceFilters<'a>,
    links: &[(usize, LinkMode)],
    ordinal: i64,
) -> Rc<ResolvedProjection<'a>> {
    let mut rp = ResolvedProjection::for_field(field);
    rp.def.alias = Some(alias.to_string());
    rp.def.ordinal = Some(ordinal);
    rp.def.override_filters = sf.override_filters;
    rp.filters = sf.filters.clone();
    rp.filter_tree = sf.filter_tree.clone();
    rp.extra_where = sf.extra_where.clone();
    rp.links = links.to_vec();
    Rc::new(rp)
}

/// Combines a peer projection's filters with an outer calculation's filters:
/// intersects by default, or overrides same-field filters in `peer` when
/// `outer.override_filters == true`.
fn combine_slice_filters<'a>(peer: &SliceFilters<'a>, outer: &SliceFilters<'a>, outer_alias: &str) -> Result<SliceFilters<'a>> {
    let outer_field_ids: Vec<Id> = outer.filters.iter().flat_map(|f| f.fields().map(|x| x.id)).collect();
    let kept_peer_filters: Vec<Rc<ResolvedFilter<'a>>> = if outer.override_filters {
        if let Some(pt) = &peer.filter_tree {
            for &fid in &outer_field_ids {
                if field_in_filled_or(pt, &peer.filters, fid) {
                    return Err(Error::Resolution(format!(
                        "override_filters on \"{outer_alias}\" cannot override a field inside an OR branch of the referenced filtered projection."
                    )));
                }
            }
        }
        peer.filters
            .iter()
            .filter(|f| !f.fields().any(|x| outer_field_ids.contains(&x.id)))
            .cloned()
            .collect()
    } else {
        peer.filters.clone()
    };

    let kept_peer_fids: Vec<usize> = kept_peer_filters.iter().map(|f| f.fid).collect();
    let peer_tree = peer
        .filter_tree
        .as_ref()
        .and_then(|t| prune_filled_tree(t, &kept_peer_fids))
        .or_else(|| {
            (!kept_peer_fids.is_empty()).then(|| FilledTree::Group("and".into(), kept_peer_fids.iter().copied().map(FilledTree::Leaf).collect()))
        });
    let outer_tree = outer.filter_tree.clone().or_else(|| {
        (!outer.filters.is_empty()).then(|| FilledTree::Group("and".into(), outer.filters.iter().map(|f| FilledTree::Leaf(f.fid)).collect()))
    });

    let mut filters = kept_peer_filters;
    filters.extend(outer.filters.iter().cloned());
    let mut extra_where = peer.extra_where.clone();
    extra_where.extend(outer.extra_where.iter().cloned());

    let mut overridden_field_ids = peer.overridden_ids();
    for id in outer.overridden_ids() {
        if !overridden_field_ids.contains(&id) {
            overridden_field_ids.push(id);
        }
    }
    let override_filters = !overridden_field_ids.is_empty();

    Ok(SliceFilters {
        filters,
        filter_tree: combine_and_trees(peer_tree, outer_tree),
        override_filters,
        overridden_field_ids,
        extra_where,
    })
}

fn field_in_filled_or(tree: &FilledTree, filters: &[Rc<ResolvedFilter<'_>>], field_id: Id) -> bool {
    fn walk(t: &FilledTree, filters: &[Rc<ResolvedFilter<'_>>], field_id: Id, under_or: bool) -> bool {
        match t {
            FilledTree::Leaf(fid) => {
                under_or && filters.iter().find(|f| f.fid == *fid).is_some_and(|f| f.fields().any(|x| x.id == field_id))
            }
            FilledTree::Group(op, kids) => {
                let is_or = under_or || op.eq_ignore_ascii_case("or");
                kids.iter().any(|k| walk(k, filters, field_id, is_or))
            }
        }
    }
    walk(tree, filters, field_id, false)
}

// ------------------------------------------------- segment links on calcs

/// Measure-level links on a calculation cascade to the aggregations it reads.
fn adopt_calculation_links<'a>(graph: &mut Graph<'a>, id: NodeId, q: &ResolvedQuery<'a>) -> Result<()> {
    let linked: Vec<Rc<ResolvedProjection<'a>>> =
        q.projections.iter().filter(|p| p.is_calculation() && p.persisted && !p.links.is_empty()).cloned().collect();
    for calc in linked {
        for field in referenced_measure_fields(&calc, q)? {
            let projs: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[id]
                .projections
                .iter()
                .filter(|p| !p.is_calculation() && p.field().map(|f| f.id == field.id).unwrap_or(false))
                .map(|p| p.proj.clone())
                .collect();
            for proj in projs {
                if proj.persisted || !component_links(&proj).is_empty() {
                    if signature(&proj) != signature(&calc) {
                        return Err(conflict(&calc, &field.name, q));
                    }
                } else {
                    proj.set_source(Some(calc.clone()));
                }
            }
        }
    }
    Ok(())
}

fn referenced_measure_fields<'a>(calc: &Rc<ResolvedProjection<'a>>, q: &ResolvedQuery<'a>) -> Result<Vec<&'a Field>> {
    let mut out: Vec<&Field> = calc.field_refs.iter().copied().filter(|f| f.is_measure()).collect();
    for a in &calc.def.projection_refs {
        let Some(p) = q.projections.iter().find(|p| p.match_alias(a)) else { continue };
        if !p.is_measure() {
            continue;
        }
        if p.is_calculation() {
            if signature(p) != signature(calc) {
                return Err(conflict(calc, &p.alias(), q));
            }
            continue;
        }
        if let Some(f) = p.field {
            if !out.iter().any(|x| x.id == f.id) {
                out.push(f);
            }
        }
    }
    Ok(out)
}

fn conflict<'a>(calc: &Rc<ResolvedProjection<'a>>, name: &str, q: &ResolvedQuery<'a>) -> Error {
    let segments: Vec<String> = component_links(calc).iter().filter_map(|(s, _)| q.segment(*s)).map(|s| s.name()).collect();
    Error::Resolution(format!(
        "Segment {} cannot be applied to calculation {}: it references {}, which aggregates outside the calculation's segment. Apply the same segment to it, or remove the reference.",
        segments.join(", "),
        calc.alias(),
        name
    ))
}

// ------------------------------------------------- bucketing and forking

type Bucket<'a> = (SliceSignature, Arc<Base<'a>>, Vec<Rc<ResolvedProjection<'a>>>);

/// Measures grouped by `(SliceSignature, universe)`; `None` when nothing is
/// segmented or filtered.
fn bucket_measures<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    q: &ResolvedQuery<'a>,
) -> Result<Option<Vec<Bucket<'a>>>> {
    let members: Vec<Rc<ResolvedProjection<'a>>> =
        graph.nodes[id].projections.iter().filter(|p| p.is_measure() && !p.is_calculation()).map(|p| p.proj.clone()).collect();
    if members.iter().all(|p| slice_signature(p).is_empty()) {
        return Ok(None);
    }
    let node_universe = graph.nodes[id].universe.clone().expect("agg universe");
    let mut buckets: Vec<Bucket<'a>> = Vec::new();
    let push = |sig: SliceSignature, uni: Arc<Base<'a>>, p: Option<Rc<ResolvedProjection<'a>>>, buckets: &mut Vec<Bucket<'a>>| match buckets
        .iter_mut()
        .find(|(s, u, _)| *s == sig && u.root.id == uni.root.id)
    {
        Some((_, _, v)) => {
            if let Some(p) = p {
                v.push(p);
            }
        }
        None => buckets.push((sig, uni, p.into_iter().collect())),
    };
    let mut groups: Vec<(SliceSignature, Vec<Rc<ResolvedProjection<'a>>>)> = Vec::new();
    for p in &members {
        let sig = slice_signature(p);
        match groups.iter_mut().find(|(s, _)| *s == sig) {
            Some((_, v)) => v.push(p.clone()),
            None => groups.push((sig, vec![p.clone()])),
        }
    }
    for (sig, projs) in groups {
        if sig.is_empty() {
            for p in projs {
                push(sig.clone(), node_universe.clone(), Some(p), &mut buckets);
            }
        } else {
            for p in projs {
                let uni = universe_for(graph, id, semantic, universes, q, &p)?;
                push(sig.clone(), uni, Some(p), &mut buckets);
            }
        }
    }
    let orphan_filter = graph.nodes[id].filters.iter().any(|f| f.is_measure() && owner_projection(&graph.nodes[id], f).is_none());
    if orphan_filter {
        push(SliceSignature::default(), node_universe, None, &mut buckets);
    }
    Ok(Some(buckets))
}

/// The persisted projection a query-level measure filter belongs to.
/// Never assigns a query-level measure filter to a projection-filtered slice
/// (so query-level `HAVING` stays on an unconstrained bucket / root `Merge`).
fn owner_projection<'a>(node: &crate::dag::Node<'a>, f: &Filtered<'a>) -> Option<Rc<ResolvedProjection<'a>>> {
    let matches_field = |p: &Projected<'a>| {
        p.proj.persisted
            && !p.is_calculation()
            && !p.proj.is_filtered()
            && !p.proj.has_lod()
            && p.field().map(|x| x.id == f.field().id).unwrap_or(false)
    };
    node.projections
        .iter()
        .find(|p| matches_field(p) && p.decorators().is_empty() && component_links(&p.proj).is_empty())
        .or_else(|| node.projections.iter().find(|p| matches_field(p) && p.decorators().is_empty()))
        .or_else(|| node.projections.iter().find(|p| matches_field(p)))
        .map(|p| p.proj.clone())
}

#[allow(clippy::too_many_arguments)]
fn fork_measures<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    projs: &[Rc<ResolvedProjection<'a>>],
    sig: &SliceSignature,
    uni: Arc<Base<'a>>,
    orig_dim_filters: &[Filtered<'a>],
    orig_tree: &FilledTree,
) -> Result<()> {
    let moved_filters: Vec<Filtered<'a>> = {
        let node = &graph.nodes[id];
        node.filters
            .iter()
            .filter(|f| f.is_measure() && owner_projection(node, f).map(|o| projs.iter().any(|p| p.pid == o.pid)).unwrap_or(false))
            .cloned()
            .collect()
    };
    let followers: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[id]
        .projections
        .iter()
        .filter(|p| {
            !p.proj.persisted
                && p.is_measure()
                && slice_signature(&p.proj).is_empty()
                && moved_filters.iter().any(|f| Some(f.field().id) == p.field().map(|x| x.id))
        })
        .map(|p| p.proj.clone())
        .collect();
    let mut built: Vec<Rc<ResolvedProjection<'a>>> = Vec::new();
    for f in &moved_filters {
        let projected = projs.iter().chain(followers.iter()).any(|p| p.field_id() == Some(f.field().id) && p.def.decorators.is_empty());
        if !projected {
            built.push(Rc::new(ResolvedProjection::for_field(f.field())));
        }
    }
    let moved: Vec<Rc<ResolvedProjection<'a>>> = projs.iter().cloned().chain(followers.iter().cloned()).collect();
    let dims: Vec<Projected<'a>> = graph.nodes[id].projections.iter().filter(|p| p.is_dimension()).cloned().collect();

    let slice_f = projs.iter().find_map(component_filters);
    let (mut eff_dim_filters, eff_tree, eff_extra_where) = match &slice_f {
        Some(sf) => build_effective_slice_filters(orig_dim_filters, orig_tree, sf),
        None => (orig_dim_filters.to_vec(), None, vec![]),
    };
    eff_dim_filters.extend(moved_filters.iter().cloned());

    let target = graph
        .live()
        .find(|c| {
            c.id != id
                && c.kind == NodeKind::Aggregation
                && dimensionally_equivalent(c, &dims, &eff_dim_filters)
                && node_slice_signature(c) == *sig
                && moved
                    .iter()
                    .chain(built.iter())
                    .all(|p| p.field.map(|f| c.universe.as_ref().map(|u| u.has_field(f.id)).unwrap_or(false)).unwrap_or(false))
        })
        .map(|c| c.id);

    match target {
        Some(t) => {
            for p in moved.iter().chain(built.iter()) {
                graph.nodes[t].add_projection(p.clone());
            }
            for f in &moved_filters {
                if !graph.nodes[t].filters.iter().any(|x| x.fid() == f.fid()) {
                    graph.nodes[t].filters.push(f.clone());
                }
            }
        }
        None => {
            let merge = if graph.nodes[id].is_root() {
                let m = create_merge_node(graph, q);
                graph.add_edge(id, m);
                m
            } else {
                graph.root()
            };
            let mut projections: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[id]
                .projections
                .iter()
                .filter(|p| p.is_dimension() || moved.iter().any(|m| m.pid == p.proj.pid))
                .map(|p| p.proj.clone())
                .collect();
            projections.extend(built.iter().cloned());
            let rfilters: Vec<Rc<ResolvedFilter<'a>>> = eff_dim_filters.iter().map(|f| f.filter.clone()).collect();
            let t = create_agg_node(graph, semantic, q, uni, projections, rfilters)?;
            if eff_tree.is_some() || !eff_extra_where.is_empty() {
                graph.nodes[t].filter_tree = eff_tree;
                graph.nodes[t].extra_where.extend(eff_extra_where);
                set_subtrees(graph, t, semantic, q)?;
            }
            graph.add_edge(t, merge);
        }
    }
    for p in &moved {
        graph.nodes[id].delete_projection(p.pid);
    }
    for f in &moved_filters {
        graph.nodes[id].delete_filter(f.fid());
    }
    Ok(())
}

/// Applies projection-scoped slice filters in place onto the home aggregation
/// node `id` (after all non-home buckets have been forked off).
fn apply_slice_filters_to_node<'a>(
    graph: &mut Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    orig_dim_filters: &[Filtered<'a>],
    orig_tree: &FilledTree,
    sf: &SliceFilters<'a>,
) -> Result<()> {
    let (mut eff_filters, eff_tree, eff_extra_where) = build_effective_slice_filters(orig_dim_filters, orig_tree, sf);
    let kept_msr_filters: Vec<Filtered<'a>> = graph.nodes[id].filters.iter().filter(|f| f.is_measure()).cloned().collect();
    eff_filters.extend(kept_msr_filters);
    graph.nodes[id].filters = eff_filters;
    graph.nodes[id].filter_tree = eff_tree;
    graph.nodes[id].extra_where.extend(eff_extra_where);
    set_subtrees(graph, id, semantic, q)
}

/// Combines query-level dimension filters with a projection's slice filters
/// (intersecting by default, or dropping query-level filters on overridden
/// fields when `override_filters: true`).
pub fn build_effective_slice_filters<'a>(
    q_dim_filters: &[Filtered<'a>],
    q_tree: &FilledTree,
    sf: &SliceFilters<'a>,
) -> (Vec<Filtered<'a>>, Option<FilledTree>, Vec<crate::dag::ExtraWhereClause<'a>>) {
    let overridden: HashSet<Id> = sf.overridden_ids().into_iter().collect();
    let kept_q: Vec<Filtered<'a>> = q_dim_filters
        .iter()
        .filter(|f| !f.fields().any(|x| overridden.contains(&x.id)))
        .cloned()
        .collect();
    let kept_q_fids: Vec<usize> = kept_q.iter().map(|f| f.fid()).collect();
    let pruned_q_tree = prune_filled_tree(q_tree, &kept_q_fids);

    let slice_tree = sf.filter_tree.clone().or_else(|| {
        (!sf.filters.is_empty()).then(|| FilledTree::Group("and".into(), sf.filters.iter().map(|f| FilledTree::Leaf(f.fid)).collect()))
    });

    let mut combined = kept_q;
    combined.extend(sf.filters.iter().cloned().map(Filtered::new));
    let combined_tree = combine_and_trees(pruned_q_tree, slice_tree)
        .or_else(|| Some(FilledTree::Group("and".into(), vec![])));
    (combined, combined_tree, sf.extra_where.clone())
}

pub fn prune_filled_tree(tree: &FilledTree, keep_fids: &[usize]) -> Option<FilledTree> {
    match tree {
        FilledTree::Leaf(fid) => keep_fids.contains(fid).then_some(FilledTree::Leaf(*fid)),
        FilledTree::Group(op, kids) => {
            let kept: Vec<FilledTree> = kids.iter().filter_map(|k| prune_filled_tree(k, keep_fids)).collect();
            if kept.is_empty() { None } else { Some(FilledTree::Group(op.clone(), kept)) }
        }
    }
}

pub fn combine_and_trees(a: Option<FilledTree>, b: Option<FilledTree>) -> Option<FilledTree> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x),
        (Some(x), Some(y)) => {
            let mut kids = Vec::new();
            match x {
                FilledTree::Group(ref op, ref xs) if op.eq_ignore_ascii_case("and") => kids.extend(xs.iter().cloned()),
                other => kids.push(other),
            }
            match y {
                FilledTree::Group(ref op, ref ys) if op.eq_ignore_ascii_case("and") => kids.extend(ys.iter().cloned()),
                other => kids.push(other),
            }
            Some(FilledTree::Group("and".into(), kids))
        }
    }
}

/// The universe a segmented or filtered measure's node must sit on.
fn universe_for<'a>(
    graph: &Graph<'a>,
    id: NodeId,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    q: &ResolvedQuery<'a>,
    p: &Rc<ResolvedProjection<'a>>,
) -> Result<Arc<Base<'a>>> {
    let node = &graph.nodes[id];
    let keys = keys_for(p, q);
    let slice_f = component_filters(p);
    let slice_dims: Vec<&Field> = slice_f.as_ref().map(SliceFilters::dimension_fields).unwrap_or_default();
    let overridden: HashSet<Id> = slice_f.as_ref().map(|sf| sf.overridden_ids().into_iter().collect()).unwrap_or_default();

    let field = p.field.expect("measure projection field");
    let mut required: Vec<&Field> = node.projections.iter().filter(|x| x.is_dimension()).filter_map(|x| x.field()).collect();
    required.extend(
        node.filters
            .iter()
            .filter(|f| f.is_dimension() && !f.fields().any(|x| overridden.contains(&x.id)))
            .flat_map(|f| f.fields().collect::<Vec<_>>()),
    );
    required.extend(slice_dims.iter().copied());
    required.push(field);
    let mut seen = HashSet::new();
    required.retain(|f| seen.insert(f.id));

    let covers = |u: &Base<'a>| required.iter().all(|f| u.has_field(f.id)) && keys.iter().all(|k| u.has_dimension(k.id));
    let current = node.universe.clone().expect("agg universe");
    if covers(&current) {
        return Ok(current);
    }
    let candidates: Vec<Arc<Base<'a>>> =
        universes.bases.iter().filter(|u| u.datasource.id == graph.datasource.id && covers(u)).cloned().collect();
    if candidates.is_empty() {
        // Check if any slice filter dimension is unreachable from every table holding `field`.
        if !slice_dims.is_empty() {
            let measure_bases: Vec<&Arc<Base<'a>>> = universes
                .bases
                .iter()
                .filter(|u| u.datasource.id == graph.datasource.id && u.has_measure(field.id))
                .collect();
            let unreachable: Vec<&str> = slice_dims
                .iter()
                .filter(|d| !measure_bases.iter().any(|b| b.has_dimension(d.id)))
                .map(|d| d.name.as_str())
                .collect();
            let tables: Vec<&str> = measure_bases.iter().map(|b| b.root.name.as_str()).collect();
            if !unreachable.is_empty() {
                return Err(Error::Resolution(format!(
                    "Filtered projection \"{}\": measure \"{}\" (on {}) cannot reach filter dimension(s) {}.",
                    p.alias(),
                    field.name,
                    tables.join(", "),
                    unreachable.join(", ")
                )));
            }
            let all_slice_names: Vec<&str> = slice_dims.iter().map(|d| d.name.as_str()).collect();
            return Err(Error::Resolution(format!(
                "Filtered projection \"{}\": no universe for measure \"{}\" (on {}) reaches all required filter dimensions ({}) together with the query's dimensions.",
                p.alias(),
                field.name,
                tables.join(", "),
                all_slice_names.join(", ")
            )));
        }

        let segments: Vec<String> = component_links(p).iter().filter_map(|(s, _)| q.segment(*s)).map(|s| s.name()).collect();
        let message = format!(
            "Segment {} cannot be applied to {}: no universe reaches key dimension {} together with the measure.",
            segments.join(", "),
            field.name,
            keys.iter().map(|k| k.name.clone()).collect::<Vec<_>>().join(", ")
        );
        if universes.bases.iter().any(|u| covers(u)) {
            return Err(Error::SegmentDatasource(message));
        }
        return Err(Error::Resolution(message));
    }
    let dims: Vec<&Field> = node.projections.iter().filter(|x| x.is_dimension()).filter_map(|x| x.field()).collect();
    let mut dim_filters: Vec<Rc<ResolvedFilter<'a>>> = node
        .filters
        .iter()
        .filter(|f| f.is_dimension() && !f.fields().any(|x| overridden.contains(&x.id)))
        .map(|f| f.filter.clone())
        .collect();
    if let Some(sf) = &slice_f {
        dim_filters.extend(sf.filters.iter().cloned());
    }
    let sorted = sort_for_max_hints_and_dims(candidates, &[field], &dims, &q.hints, &dim_filters, semantic);
    Ok(sorted[0].clone())
}
