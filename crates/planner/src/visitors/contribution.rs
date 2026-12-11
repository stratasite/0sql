//! Rails `ContributionVisitor`: a measure decorated as a share of total
//! divides itself by the same measure aggregated over the partition the
//! decorator names, computed in a sibling node.

use crate::dag::{Entity, Filtered, Graph, MultiExpr, NodeId, NodeKind, Projected, Reference};
use crate::resolved::{ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::sql::expr::entity_gsub;
use crate::visitors::alias::SKIP_ALIAS_PREFIX;
use crate::visitors::grain::{create_agg_node, create_merge_node, dimensionally_equivalent};
use crate::{Error, Result};
use std::rc::Rc;
use zsql_semantic::{Field, SemanticModel};
use zsql_spec::{Decorator, DecoratorKind};

pub fn run<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Result<()> {
    let node = graph.root();
    let measures: Vec<Projected<'a>> = graph.nodes[node]
        .projections
        .iter()
        .filter(|p| p.decorators().iter().any(|d| d.kind == DecoratorKind::Contribute))
        .cloned()
        .collect();
    if measures.is_empty() {
        return Ok(());
    }
    if !graph.nodes[node].is_merge() {
        let merge = create_merge_node(graph, q);
        graph.add_edge(node, merge);
    }
    for mp in measures {
        let r = graph.nodes[node].get_ref(mp.proj.pid, mp.proj.field_id()).cloned();
        if let Some(Reference::Node { entity: Entity::Proj(re_calc), node: re_agg }) = r.clone() {
            if graph.nodes[re_agg].purpose == Some("lod_include") {
                process_lod_include(graph, semantic, q, &mp, re_agg, re_calc)?;
                continue;
            }
        }
        if mp.is_calculation() {
            process_calculation(graph, semantic, q, &mp)?;
        } else if let Some(Reference::Multi { expression: Some(MultiExpr::Semantic(exp)), .. }) = r {
            process_compound(graph, semantic, q, &mp, node, exp)?;
        } else {
            let agg =
                graph.live().find(|n| n.kind == NodeKind::Aggregation && n.has_proj(mp.proj.pid) && n.purpose.is_none()).map(|n| n.id);
            let agg = agg.ok_or_else(|| Error::Resolution(format!("No aggregation node holds {}", mp.identity())))?;
            process_table(graph, semantic, q, &mp, agg)?;
        }
    }
    Ok(())
}

fn contributor(mp: &Projected) -> Decorator {
    mp.decorators().into_iter().find(|d| d.kind == DecoratorKind::Contribute).cloned().expect("contributor")
}

fn other_decorators(mp: &Projected) -> Vec<Decorator> {
    mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Contribute).cloned().collect()
}

fn process_table<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    agg: NodeId,
) -> Result<()> {
    let c = contributor(mp);
    if graph.root() == agg {
        let merge = create_merge_node(graph, q);
        graph.add_edge(agg, merge);
    }
    let field = mp.field().expect("measure field");
    let total = total_calculation(graph, semantic, q, field, &c, Some(agg))?;
    let sql = if mp.proj.is_filtered() {
        format!("[{}] / ([{}]*1.00)", mp.alias, total.alias())
    } else {
        format!("[{}]@m / ([{}]*1.00)", field.name, total.alias())
    };
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &sql)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = other_decorators(mp);
    final_calc.def.order_by = mp.proj.def.order_by;
    let root = graph.root();
    graph.nodes[root].replace_projection(mp.proj.pid, Rc::new(final_calc));
    Ok(())
}

/// Share-of-total (`contribute`) over a `lod: include` or Rule 4c `auto_include` projection:
/// sums the rolled-up `lod_include` output across `denominator_dimensions` in a sibling Merge CTE.
fn process_lod_include<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    re_agg: NodeId,
    re_calc: Rc<ResolvedProjection<'a>>,
) -> Result<()> {
    let c = contributor(mp);
    let root = graph.root();
    let denom_dims = denominator_dimensions(&c, q);
    let denom_alias = format!("__contrib_{}", mp.proj.def.reference);
    let denom_sql = format!("sum([{}])", re_calc.alias());
    let mut denom_calc = (*q.static_calc(semantic, &denom_alias, &denom_sql)).clone_shallow();
    denom_calc.def.calculation_data_type = Some("decimal".into());
    let denom_calc = Rc::new(denom_calc);

    let mut denom_projs = denom_dims.clone();
    denom_projs.push(denom_calc.clone());
    let mut denom_node = crate::dag::Node::merge(denom_projs, vec![], graph.dialect.final_pass_measure_join_type().to_string());
    denom_node.should_group_by = Some(!denom_dims.is_empty());
    denom_node.purpose = Some("lod_contrib_denom");
    let denom_id = graph.add_node(denom_node);
    graph.add_edge(re_agg, denom_id);
    graph.nodes[denom_id].field_refs.insert(
        crate::dag::RefKey::Proj(denom_calc.pid),
        Reference::Multi {
            entity: Entity::Proj(denom_calc.clone()),
            expression: Some(MultiExpr::Calc(denom_calc.clone())),
            sources: vec![Reference::Node { entity: Entity::Proj(re_calc.clone()), node: re_agg }],
        },
    );
    graph.add_edge(denom_id, root);

    let ratio_sql = format!("[{}] / ([{}]*1.00)", re_calc.alias(), denom_alias);
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &ratio_sql)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = other_decorators(mp);
    final_calc.def.order_by = mp.proj.def.order_by;
    let final_calc = Rc::new(final_calc);
    graph.nodes[root].field_refs.insert(
        crate::dag::RefKey::Proj(final_calc.pid),
        Reference::Multi {
            entity: Entity::Proj(final_calc.clone()),
            expression: Some(MultiExpr::Calc(final_calc.clone())),
            sources: vec![
                Reference::Node { entity: Entity::Proj(re_calc), node: re_agg },
                Reference::Node { entity: Entity::Proj(denom_calc), node: denom_id },
            ],
        },
    );
    graph.nodes[root].replace_projection(mp.proj.pid, final_calc);
    Ok(())
}

fn process_compound<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    merge: NodeId,
    exp: &'a zsql_semantic::Expression,
) -> Result<()> {
    let c = contributor(mp);
    let mut numerator = exp.sql.clone().unwrap_or_default();
    let refs: Vec<&Field> = exp.dimension_ref_ids.iter().chain(exp.measure_ref_ids.iter()).filter_map(|i| semantic.field(*i)).collect();
    for f in &refs {
        let t = if f.is_dimension() { "@D" } else { "@M" };
        numerator = entity_gsub(&numerator, &f.name, &format!("[{}]{}", f.name, t));
    }
    let mut denominator = numerator.clone();
    for m in refs.iter().filter(|f| f.is_measure()) {
        let total = total_calculation(graph, semantic, q, m, &c, None)?;
        denominator = entity_gsub(&denominator, &m.name, &format!("[{}]", total.alias()));
    }
    let sql = format!("({}) / \n\t\t({})*1.00", numerator, denominator);
    let calc = q.static_calc(semantic, &mp.alias, &sql);
    let key = mp.proj.field_id().map(crate::dag::RefKey::Field).unwrap_or(crate::dag::RefKey::Proj(mp.proj.pid));
    if let Some(Reference::Multi { expression, .. }) = graph.nodes[merge].field_refs.get_mut(&key) {
        *expression = Some(MultiExpr::Calc(calc));
    }
    Ok(())
}

fn process_calculation<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>, mp: &Projected<'a>) -> Result<()> {
    let c = contributor(mp);
    let root = graph.root();
    let numerator = mp.proj.def.sql.clone().unwrap_or_default();
    let mut denominator = update_denominator_fields(graph, semantic, q, &mp.proj, &numerator, &c)?;
    for r in mp.proj.def.projection_refs.clone() {
        denominator = update_denominator_projection_refs(graph, semantic, q, &denominator, &r, root, &c, &mp.proj)?;
    }
    let sql = format!("({}) / \n\t\t({})", numerator, denominator);
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &sql)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = other_decorators(mp);
    final_calc.def.order_by = mp.proj.def.order_by;
    graph.nodes[root].replace_projection(mp.proj.pid, Rc::new(final_calc));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_denominator_projection_refs<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    sql: &str,
    alias: &str,
    merge: NodeId,
    c: &Decorator,
    parent: &Rc<ResolvedProjection<'a>>,
) -> Result<String> {
    let Some(pj) = graph.nodes[merge].projections.iter().find(|p| p.proj.match_alias(alias)).cloned() else { return Ok(sql.to_string()) };
    let mut out = sql.to_string();
    if !pj.is_calculation() && pj.is_measure() && pj.proj.pid != parent.pid {
        let pj_agg = if pj.proj.is_filtered() {
            graph.live().find(|n| n.kind == NodeKind::Aggregation && n.has_proj(pj.proj.pid) && n.purpose.is_none()).map(|n| n.id)
        } else {
            None
        };
        let total = total_calculation(graph, semantic, q, pj.field().expect("field"), c, pj_agg)?;
        out = entity_gsub(&out, &pj.proj.alias(), &format!("[{}]", total.alias()));
    } else if pj.is_calculation() && pj.proj.pid != parent.pid {
        // The referenced calculation's own formula, totalled, goes in for
        // its alias, as the temporal visitor does. Its measures were
        // swapped in a formula that only named it by alias, so the inner
        // calculation kept the current values and every share came to 1.
        let mut inner = pj.proj.def.sql.clone().unwrap_or_default();
        inner = update_denominator_fields(graph, semantic, q, &pj.proj, &inner, c)?;
        for sub in pj.proj.def.projection_refs.clone() {
            inner = update_denominator_projection_refs(graph, semantic, q, &inner, &sub, merge, c, &pj.proj)?;
        }
        out = entity_gsub(&out, &pj.proj.alias(), &format!("({inner})"));
    }
    Ok(out)
}

fn update_denominator_fields<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    calc: &Rc<ResolvedProjection<'a>>,
    sql: &str,
    c: &Decorator,
) -> Result<String> {
    let mut out = sql.to_string();
    for m in calc.field_refs.iter().filter(|f| f.is_measure()) {
        let total = total_calculation(graph, semantic, q, m, c, None)?;
        out = entity_gsub(&out, &m.name, &format!("[{}]", total.alias()));
    }
    Ok(out)
}

fn digest(name: &str, prefix: &str) -> String {
    format!("{}{}{}", SKIP_ALIAS_PREFIX, prefix, &format!("{:x}", md5::compute(name.as_bytes()))[..9])
}

/// The `__msrtotal_…` static on the partition-total node for the measure.
fn total_calculation<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    measure: &'a Field,
    c: &Decorator,
    agg: Option<NodeId>,
) -> Result<Rc<ResolvedProjection<'a>>> {
    let agg = match agg {
        Some(a) => a,
        None => graph
            .live()
            .find(|n| {
                n.kind == NodeKind::Aggregation
                    && n.has_field(measure.id)
                    && crate::visitors::segmentation::node_slice_signature(n).is_empty()
            })
            .or_else(|| graph.live().find(|n| n.kind == NodeKind::Aggregation && n.has_field(measure.id)))
            .map(|n| n.id)
            .ok_or_else(|| Error::Resolution(format!("No aggregation node holds {}", measure.name)))?,
    };
    let slice_sig = crate::visitors::segmentation::node_slice_signature(&graph.nodes[agg]);
    let total_node = find_or_create_total_node(graph, semantic, q, measure, c, agg)?;
    let digest_key = if slice_sig.filter_key.is_empty() {
        measure.name.clone()
    } else {
        format!("{}|{}", measure.name, slice_sig.filter_key)
    };
    let alias = digest(&digest_key, "total_");
    if let Some(existing) = graph.nodes[total_node].projections.iter().find(|p| p.is_calculation() && p.proj.match_alias(&alias)) {
        return Ok(existing.proj.clone());
    }
    let calc = (*q.static_calc(semantic, &alias, &format!("[{}]@m", measure.name))).clone_shallow();
    calc.set_source(
        graph.nodes[agg].projections.iter().find(|p| p.field().map(|f| f.id == measure.id).unwrap_or(false)).map(|p| p.proj.clone()),
    );
    let calc = Rc::new(calc);
    graph.nodes[total_node].add_projection(calc.clone());
    Ok(calc)
}

fn find_or_create_total_node<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    measure: &'a Field,
    c: &Decorator,
    agg: NodeId,
) -> Result<NodeId> {
    let dims: Vec<Rc<ResolvedProjection<'a>>> = denominator_dimensions(c, q);
    let q_denom_filters: Vec<Rc<ResolvedFilter<'a>>> = denominator_filters(c, q, measure);
    let dims_w: Vec<Projected<'a>> = dims.iter().cloned().map(Projected::new).collect();
    let slice_sig = crate::visitors::segmentation::node_slice_signature(&graph.nodes[agg]);
    let slice_f = if slice_sig.has_filters() {
        graph.nodes[agg]
            .projections
            .iter()
            .filter(|p| p.is_measure())
            .find_map(|p| crate::visitors::segmentation::component_filters(&p.proj))
    } else {
        None
    };

    let (filters, filters_w, eff_tree, eff_extra_where) = match &slice_f {
        Some(sf) => {
            let q_dim_w: Vec<Filtered<'a>> =
                q_denom_filters.iter().filter(|f| f.is_dimension()).cloned().map(Filtered::new).collect();
            let q_msr_w: Vec<Filtered<'a>> =
                q_denom_filters.iter().filter(|f| f.is_measure()).cloned().map(Filtered::new).collect();
            let q_dim_fids: Vec<usize> = q_dim_w.iter().map(|f| f.fid()).collect();
            let q_dim_tree = crate::visitors::segment_fork::prune_filled_tree(&q.tree, &q_dim_fids)
                .unwrap_or_else(|| crate::resolved::FilledTree::Group("and".into(), vec![]));
            let (mut eff_w, eff_t, eff_ew) =
                crate::visitors::segment_fork::build_effective_slice_filters(&q_dim_w, &q_dim_tree, sf);
            eff_w.extend(q_msr_w);
            let eff_r: Vec<Rc<ResolvedFilter<'a>>> = eff_w.iter().map(|f| f.filter.clone()).collect();
            (eff_r, eff_w, eff_t, eff_ew)
        }
        None => {
            let fw: Vec<Filtered<'a>> = q_denom_filters.iter().cloned().map(Filtered::new).collect();
            (q_denom_filters, fw, None, vec![])
        }
    };

    let found = graph
        .live()
        .find(|n| {
            n.id != agg
                && n.kind == NodeKind::Aggregation
                && n.universe.as_ref().map(|u| u.has_measure(measure.id)).unwrap_or(false)
                && dimensionally_equivalent(n, &dims_w, &filters_w)
                && crate::visitors::segmentation::node_slice_signature(n) == slice_sig
                && n.purpose.is_none()
        })
        .map(|n| n.id);
    if let Some(t) = found {
        return Ok(t);
    }
    let base = graph.nodes[agg].universe.clone().expect("agg universe");
    let root = graph.root();
    let total = create_agg_node(graph, semantic, q, base, dims, filters)?;
    if eff_tree.is_some() || !eff_extra_where.is_empty() {
        graph.nodes[total].filter_tree = eff_tree;
        graph.nodes[total].extra_where.extend(eff_extra_where);
        crate::resolver::set_subtrees(graph, total, semantic, q)?;
    }
    graph.add_edge(total, root);
    for input in graph.nodes[agg].inputs.clone() {
        match graph.nodes[agg].strategies.iter().find(|s| s.node == input).cloned() {
            Some(s) => graph.add_strategy_edge(s, total),
            None => graph.add_edge(input, total),
        }
    }
    // Preserve `lod: fixed` entity-join `field_refs` (e.g. `Spend Tier`) when the
    // denominator groups by a `LodEntityJoin` dimension.
    let strat_nodes: Vec<NodeId> = graph.nodes[agg].strategies.iter().map(|s| s.node).collect();
    let entity_refs: Vec<(crate::dag::RefKey, Reference<'a>)> = graph.nodes[agg]
        .field_refs
        .iter()
        .filter(|(_, r)| matches!(r, Reference::Node { node, .. } if strat_nodes.contains(node)))
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    for (k, v) in entity_refs {
        graph.nodes[total].field_refs.insert(k, v);
    }
    Ok(total)
}

/// Rails `Contributor#denominator_dimensions`.
fn denominator_dimensions<'a>(c: &Decorator, q: &ResolvedQuery<'a>) -> Vec<Rc<ResolvedProjection<'a>>> {
    let dims: Vec<Rc<ResolvedProjection<'a>>> = q.projections.iter().filter(|p| p.is_dimension()).cloned().collect();
    let refs = c.strs("partition_refs");
    let auto = c.is_null("partition_refs") || refs.iter().any(|r| r == "-1");
    if !auto {
        return dims
            .into_iter()
            .filter(|p| {
                refs.iter().any(|r| {
                    if let Some(pref) = r.strip_prefix("proj:") {
                        p.def.reference == pref
                    } else {
                        p.def.field_uid.as_deref() == Some(r.as_str())
                    }
                })
            })
            .collect();
    }
    let date = dims.iter().find(|p| p.field.map(|f| f.is_date()).unwrap_or(false)).cloned();
    let partitioning: Vec<Rc<ResolvedProjection<'a>>> =
        dims.iter().filter(|p| date.as_ref().map(|d| d.pid != p.pid).unwrap_or(true)).cloned().collect();
    match (&date, partitioning.len()) {
        (Some(d), n) if n > 0 => vec![d.clone()],
        (Some(_), 0) => vec![],
        (None, 1) => vec![],
        (None, n) if n > 1 => vec![partitioning[0].clone()],
        _ => vec![],
    }
}

/// Rails `Contributor#denominator_filters`.
fn denominator_filters<'a>(c: &Decorator, q: &ResolvedQuery<'a>, measure: &Field) -> Vec<Rc<ResolvedFilter<'a>>> {
    let filters: Vec<Rc<ResolvedFilter<'a>>> = q.filters.iter().filter(|f| f.field.id != measure.id).cloned().collect();
    if !c.bool("ignore_partition_filters", true) {
        return filters;
    }
    // A total level is handed the detail's answer (see `crate::totals`):
    // which filters to ignore depends on what is projected, and a level
    // projects less.
    let ignorable: Vec<String> = if c.is_null(crate::totals::IGNORE_FILTER_REFS) {
        let dim_uids: Vec<String> = q.projections.iter().filter(|p| p.is_dimension()).filter_map(|p| p.def.field_uid.clone()).collect();
        let denom_uids: Vec<String> = denominator_dimensions(c, q).iter().filter_map(|p| p.def.field_uid.clone()).collect();
        dim_uids.into_iter().filter(|u| !denom_uids.contains(u)).collect()
    } else {
        c.strs(crate::totals::IGNORE_FILTER_REFS)
    };
    let ignorable: Vec<&String> = ignorable.iter().collect();
    filters.into_iter().filter(|f| f.is_date() || f.fields().all(|x| !ignorable.contains(&&x.uid))).collect()
}
