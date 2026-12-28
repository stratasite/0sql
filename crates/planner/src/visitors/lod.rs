//! Explicit Level-of-Detail (`ProjectionSpec.lod`) visitor.
//!
//! Realizes all `LodSpec` plans emitted by `decompose.rs`:
//! - `LodSpec::Include`: isolated inner sub-query at `query_dims ∪ include_dims`
//!   rolled up via a private grouping `re_agg` `Merge` to `query_dims`.
//! - `LodSpec::Exclude`: coarser aggregation sub-query at `query_dims − exclude_dims`.
//! - `LodSpec::FixedCoarse`: coarser aggregation sub-query at `fixed_dims ⊆ query_dims`
//!   (including `fixed: []` grand total via `CROSS JOIN`).
//! - `LodSpec::FixedRollup`: 3-CTE pattern for `fixed_dims ⊄ query_dims` —
//!   CTE 1 computes entity totals at `fixed_dims` (`WHERE <dims> IS NOT NULL`),
//!   CTE 2 computes `SELECT DISTINCT <query_dims>, <fixed_dims>` from the fact universe,
//!   and `re_agg` joins CTE 2 `LEFT JOIN` CTE 1 on plain `=` and aggregates by `<query_dims>`.
//! - `LodSpec::FixedEntity`: 1:1 entity-attribute CTE keyed on `fixed_dims` with
//!   `WHERE <dims> IS NOT NULL`, attached via `StrategyKind::LodEntityJoin`
//!   (`LEFT JOIN` on plain `=`) to every consuming node projecting the entity dimension.

use crate::dag::{Entity, ExtraWhereClause, Filtered, Graph, MultiExpr, Node, NodeId, NodeKind, RefKey, Reference, Strategy, StrategyKind};
use crate::decompose::LodSpec;
use crate::pruner::sort_for_max_hints_and_dims;
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use crate::resolver::{self, Options};
use crate::universe::Universes;
use crate::visitors::grain::{covered_elsewhere, create_agg_node, create_merge_node};
use crate::visitors::segment_fork::{build_effective_slice_filters, prune_filled_tree};
use crate::{Error, Result};
use std::rc::Rc;
use zsql_dialect::Dialects;
use zsql_semantic::{Field, FieldKind, Id, SemanticModel};
use zsql_spec::{CalcKind, LodDim, LodQueryFilters};

pub fn run<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    specs: &[LodSpec],
) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    // 1. Measure-producing LODs first (so any sub-graphs they create that also
    //    project a `FixedEntity` dimension already exist when step 2 runs).
    for spec in specs {
        match spec {
            LodSpec::Include { .. } => apply_include(graph, semantic, universes, dialects, q, spec)?,
            LodSpec::Exclude { .. } => apply_coarse(graph, semantic, universes, dialects, q, spec)?,
            LodSpec::FixedCoarse { .. } => apply_coarse(graph, semantic, universes, dialects, q, spec)?,
            LodSpec::FixedRollup { .. } => apply_fixed_rollup(graph, semantic, universes, dialects, q, spec)?,
            LodSpec::FixedEntity { .. } => {}
        }
    }
    // 2. `FixedEntity` (1:1 entity-attribute `LEFT JOIN`) last so it binds onto
    //    every consuming `Aggregation`/`Query` node across the entire graph.
    for spec in specs {
        if matches!(spec, LodSpec::FixedEntity { .. }) {
            apply_fixed_entity(graph, semantic, universes, dialects, q, spec)?;
        }
    }
    Ok(())
}

// ------------------------------------------------ shared filter & sub-graph helpers

/// Selects query-level dimension filters per `LodQueryFilters` and intersects or
/// overrides them with any projection-scoped slice filters on `owner`.
fn select_lod_filters<'a>(
    q: &ResolvedQuery<'a>,
    owner: Option<&Rc<ResolvedProjection<'a>>>,
    query_filters: LodQueryFilters,
    excluded_ids: Option<&[Id]>,
    kept_only_ids: Option<&[Id]>,
) -> (Vec<Rc<ResolvedFilter<'a>>>, FilledTree, Vec<ExtraWhereClause<'a>>) {
    let base_filters: Vec<Rc<ResolvedFilter<'a>>> = match query_filters {
        LodQueryFilters::Apply => q.filters.iter().filter(|f| f.is_dimension()).cloned().collect(),
        LodQueryFilters::Ignore => vec![],
        LodQueryFilters::IgnoreExcluded => q
            .filters
            .iter()
            .filter(|f| {
                if !f.is_dimension() {
                    return false;
                }
                if let Some(excl) = excluded_ids {
                    return f.fields().all(|x| !excl.contains(&x.id));
                }
                if let Some(kept) = kept_only_ids {
                    return f.fields().all(|x| kept.contains(&x.id));
                }
                true
            })
            .cloned()
            .collect(),
    };
    let base_fids: Vec<usize> = base_filters.iter().map(|f| f.fid).collect();
    let base_tree = prune_filled_tree(&q.tree, &base_fids)
        .unwrap_or_else(|| FilledTree::Group("and".into(), base_fids.iter().map(|&fid| FilledTree::Leaf(fid)).collect()));

    match owner.and_then(crate::visitors::segmentation::component_filters) {
        Some(sf) => {
            let base_w: Vec<Filtered<'a>> = base_filters.into_iter().map(Filtered::new).collect();
            let (eff_w, eff_tree, eff_ew) = build_effective_slice_filters(&base_w, &base_tree, &sf);
            let fs: Vec<Rc<ResolvedFilter<'a>>> = eff_w.into_iter().map(|f| f.filter).collect();
            let tr = eff_tree.unwrap_or_else(|| FilledTree::Group("and".into(), vec![]));
            (fs, tr, eff_ew)
        }
        None => (base_filters, base_tree, vec![]),
    }
}

fn resolve_lod_dim<'a>(semantic: &'a SemanticModel, ld: &LodDim, alias: &str) -> Result<(&'a Field, Rc<ResolvedProjection<'a>>)> {
    let f = semantic
        .field_by_uid(&ld.field_uid, Some(FieldKind::Dimension))
        .ok_or_else(|| Error::Resolution(format!("LOD \"{alias}\" references unknown dimension '{}'.", ld.field_uid)))?;
    let mut rp = ResolvedProjection::for_field(f);
    rp.def.decorators = ld.decorators.clone();
    Ok((f, Rc::new(rp)))
}

fn same_lod_dim(p: &ResolvedProjection, ld: &LodDim) -> bool {
    !p.is_calculation()
        && p.def.field_uid.as_deref() == Some(ld.field_uid.as_str())
        && p.def.decorators.iter().map(zsql_spec::Decorator::column_key).eq(ld.decorators.iter().map(zsql_spec::Decorator::column_key))
}

/// An excluded dimension: written bare it is the field at whatever grain
/// the query projects it, `date` excluding `day(date)`.
fn excludes(p: &ResolvedProjection, ld: &LodDim) -> bool {
    if ld.decorators.is_empty() {
        !p.is_calculation() && p.def.field_uid.as_deref() == Some(ld.field_uid.as_str())
    } else {
        same_lod_dim(p, ld)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_and_import_sub_graph<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    sub_name: String,
    projections: Vec<Rc<ResolvedProjection<'a>>>,
    filters: Vec<Rc<ResolvedFilter<'a>>>,
    tree: FilledTree,
    extra_where: Vec<ExtraWhereClause<'a>>,
    not_null_dims: &[&'a Field],
) -> Result<NodeId> {
    let mut req_dims: Vec<&'a Field> = extra_where.iter().flat_map(|ew| ew.fields.iter().copied()).collect();
    for d in not_null_dims {
        if !req_dims.iter().any(|x| x.id == d.id) {
            req_dims.push(d);
        }
    }
    let sub = ResolvedQuery {
        def: zsql_spec::Query::planner_sub(sub_name),
        projections,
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
    let opts = Options {
        auto_level_dims: false,
        datasource: Some(graph.datasource),
        required_dims: req_dims,
        segment_keys: false,
        has_auto_includes: false,
    };
    let mut sub_graph = resolver::resolve_with(semantic, universes, dialects, &sub, &opts)?;
    sub_graph.dialect = graph.dialect.clone();

    let mut all_ew = extra_where;
    for d in not_null_dims {
        all_ew.push(ExtraWhereClause { sql: format!("[{}]@d IS NOT NULL", d.name), fields: vec![*d] });
    }
    if !all_ew.is_empty() {
        for sid in sub_graph.post_order() {
            if sub_graph.nodes[sid].kind == NodeKind::Aggregation {
                let uni = sub_graph.nodes[sid].universe.clone();
                let mut added = false;
                for ew in &all_ew {
                    if uni.as_ref().is_none_or(|u| ew.fields.iter().all(|f| u.has_field(f.id))) {
                        sub_graph.nodes[sid].extra_where.push(ew.clone());
                        added = true;
                    }
                }
                if added {
                    resolver::set_subtrees(&mut sub_graph, sid, semantic, &sub)?;
                }
            }
        }
    }

    crate::visitors::segment_fork::run(&mut sub_graph, semantic, universes, &sub)?;
    crate::visitors::complex_measure::run(&mut sub_graph, semantic, universes, dialects, &sub)?;
    crate::visitors::exclusion::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::inclusion::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::snapshot::run(&mut sub_graph, semantic, &sub)?;
    crate::visitors::top_n::run(&mut sub_graph, semantic, universes, dialects, &sub)?;

    Ok(graph.import(sub_graph))
}

fn ensure_root_merge<'a>(graph: &mut Graph<'a>, q: &ResolvedQuery<'a>) -> NodeId {
    let cur = graph.root();
    if graph.nodes[cur].is_merge() {
        return cur;
    }
    let m = create_merge_node(graph, q);
    graph.add_edge(cur, m);
    m
}

fn cleanup_placeholder_holders(graph: &mut Graph, pid: usize, holder_nodes: &[NodeId], preserve_filters: bool) -> bool {
    let mut kept_filter_spine = false;
    for &nid in holder_nodes {
        if graph.nodes[nid].removed {
            continue;
        }
        graph.nodes[nid].delete_projection(pid);
        let has_measure =
            graph.nodes[nid].projections.iter().any(|p| p.is_measure()) || graph.nodes[nid].filters.iter().any(|f| f.is_measure());
        let holds_needed_dim_filters = preserve_filters
            && (!graph.nodes[nid].filters.is_empty()
                || !graph.nodes[nid].extra_where.is_empty()
                || !graph.nodes[nid].strategies.is_empty());
        if !has_measure {
            if holds_needed_dim_filters {
                graph.nodes[nid].should_group_by = Some(true);
                kept_filter_spine = true;
            } else if covered_elsewhere(graph, nid) {
                graph.destroy_node(nid);
            }
        }
    }
    kept_filter_spine
}

// ------------------------------------------------ 1. LodSpec::Include

fn apply_include<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    spec: &LodSpec,
) -> Result<()> {
    let LodSpec::Include { field_id, calc_alias, include_dims, measure_uids, outer_sql, outer_dim_uids, outer_measure_uids, query_filters } =
        spec
    else {
        return Ok(());
    };

    let holder_nodes: Vec<NodeId> = graph
        .live()
        .filter(|n| n.kind == NodeKind::Aggregation && n.projections.iter().any(|p| p.field().map(|f| f.id == *field_id).unwrap_or(false)))
        .map(|n| n.id)
        .collect();

    let Some(placeholder) = q.projections.iter().find(|p| p.field_id() == Some(*field_id)).cloned() else {
        return Ok(());
    };

    let outer_dims: Vec<Rc<ResolvedProjection<'a>>> =
        q.projections.iter().filter(|p| p.is_dimension() && !p.is_carried()).cloned().collect();

    let mut sub_projs: Vec<Rc<ResolvedProjection<'a>>> = outer_dims.clone();
    let mut next_ord = sub_projs.iter().filter_map(|p| p.def.ordinal).max().map(|m| m + 1).unwrap_or(0);

    for ld in include_dims {
        let (_, rp_rc) = resolve_lod_dim(semantic, ld, calc_alias)?;
        if !outer_dims.iter().any(|p| same_lod_dim(p, ld)) {
            let mut rp = (*rp_rc).clone_shallow();
            rp.def.ordinal = Some(next_ord);
            next_ord += 1;
            sub_projs.push(Rc::new(rp));
        }
    }
    for uid in measure_uids {
        let m = semantic
            .field_by_uid(uid, Some(FieldKind::Measure))
            .ok_or_else(|| Error::Resolution(format!("LOD \"{calc_alias}\" references unknown measure '{uid}'.")))?;
        if !sub_projs.iter().any(|p| !p.is_calculation() && p.field_id() == Some(m.id)) {
            let mut rp = ResolvedProjection::for_field(m);
            rp.def.ordinal = Some(next_ord);
            next_ord += 1;
            sub_projs.push(Rc::new(rp));
        }
    }

    let (sub_filters, sub_tree, extra_where) = select_lod_filters(q, Some(&placeholder), *query_filters, None, None);
    let inner_root = build_and_import_sub_graph(
        graph,
        semantic,
        universes,
        dialects,
        q,
        format!("{}-lod-inc-{}", q.def.name.clone().unwrap_or_default(), calc_alias),
        sub_projs,
        sub_filters,
        sub_tree,
        extra_where,
        &[],
    )?;

    let outer_m_fields: Vec<&'a Field> =
        outer_measure_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect();
    let outer_d_fields: Vec<&'a Field> =
        outer_dim_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension))).collect();

    let mut re_agg_calc = ResolvedProjection::for_calc_typed(
        outer_sql.clone(),
        placeholder.alias(),
        placeholder.def.ordinal,
        outer_m_fields.clone(),
        outer_d_fields.clone(),
        Some(CalcKind::PostAgg),
        false,
    );
    re_agg_calc.def.calculation_data_type = placeholder.field.and_then(|f| f.data_type).map(|dt| dt.name().to_string());
    re_agg_calc.def.hidden = placeholder.def.hidden;
    let re_agg_calc = Rc::new(re_agg_calc);

    let mut re_agg_projs = outer_dims.clone();
    re_agg_projs.push(re_agg_calc.clone());
    let mut re_agg_node = Node::merge(re_agg_projs, vec![], graph.dialect.final_pass_measure_join_type().to_string());
    re_agg_node.should_group_by = Some(!outer_dims.is_empty());
    re_agg_node.purpose = Some("lod_include");
    let re_agg = graph.add_node(re_agg_node);
    graph.add_edge(inner_root, re_agg);

    let mut calc_sources = Vec::new();
    for d in &outer_d_fields {
        if let Some(ip) = graph.nodes[inner_root].projections.iter().find(|p| p.field().map(|f| f.id == d.id).unwrap_or(false)) {
            calc_sources.push(Reference::Node { entity: Entity::Proj(ip.proj.clone()), node: inner_root });
        }
    }
    for m in &outer_m_fields {
        if let Some(ip) = graph.nodes[inner_root].projections.iter().find(|p| p.field().map(|f| f.id == m.id).unwrap_or(false)) {
            calc_sources.push(Reference::Node { entity: Entity::Proj(ip.proj.clone()), node: inner_root });
        }
    }
    graph.nodes[re_agg].field_refs.insert(
        RefKey::Proj(re_agg_calc.pid),
        Reference::Multi {
            entity: Entity::Proj(re_agg_calc.clone()),
            expression: Some(MultiExpr::Calc(re_agg_calc.clone())),
            sources: calc_sources,
        },
    );

    let main_root = ensure_root_merge(graph, q);
    let preserve_filters = *query_filters != LodQueryFilters::Apply && !q.filters.is_empty();
    if cleanup_placeholder_holders(graph, placeholder.pid, &holder_nodes, preserve_filters) {
        graph.nodes[main_root].join_type = "inner".into();
    }
    graph.add_edge(re_agg, main_root);
    graph.nodes[main_root]
        .field_refs
        .insert(RefKey::Proj(placeholder.pid), Reference::Node { entity: Entity::Proj(re_agg_calc), node: re_agg });
    Ok(())
}

// ------------------------------------------------ 2. LodSpec::Exclude & LodSpec::FixedCoarse

fn apply_coarse<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    spec: &LodSpec,
) -> Result<()> {
    let (proj_ref, calc_alias, is_exclude, lod_dims, measure_uids, dim_uids, calc_sql, query_filters) = match spec {
        LodSpec::Exclude { proj_ref, calc_alias, exclude_dims, measure_uids, dim_uids, calc_sql, query_filters, .. } => {
            (proj_ref, calc_alias, true, exclude_dims, measure_uids, dim_uids, calc_sql, *query_filters)
        }
        LodSpec::FixedCoarse { proj_ref, calc_alias, fixed_dims, measure_uids, dim_uids, calc_sql, query_filters, .. } => {
            (proj_ref, calc_alias, false, fixed_dims, measure_uids, dim_uids, calc_sql, *query_filters)
        }
        _ => return Ok(()),
    };

    let Some(target_proj) = q.projections.iter().find(|p| p.def.reference == *proj_ref).cloned() else {
        return Ok(());
    };

    let holder_nodes: Vec<NodeId> =
        graph.live().filter(|n| n.kind == NodeKind::Aggregation && n.has_proj(target_proj.pid)).map(|n| n.id).collect();

    let outer_dims: Vec<Rc<ResolvedProjection<'a>>> =
        q.projections.iter().filter(|p| p.is_dimension() && !p.is_carried()).cloned().collect();

    let lod_dim_ids: Vec<Id> =
        lod_dims.iter().filter_map(|ld| semantic.field_by_uid(&ld.field_uid, Some(FieldKind::Dimension)).map(|f| f.id)).collect();

    if is_exclude {
        for ld in lod_dims.iter().filter(|ld| !outer_dims.iter().any(|p| excludes(p, ld))) {
            let name =
                semantic.field_by_uid(&ld.field_uid, Some(FieldKind::Dimension)).map(|f| f.name.clone()).unwrap_or(ld.field_uid.clone());
            graph.warn(
                crate::dag::Warning::new(
                    "lod_dimension_not_projected",
                    format!("{calc_alias} excludes {name} at a grain the query does not project, so nothing is excluded. Exclude it as projected, or bare."),
                )
                .projection(calc_alias.clone())
                .field(ld.field_uid.clone()),
            );
        }
    }
    let target_dims: Vec<Rc<ResolvedProjection<'a>>> = if is_exclude {
        outer_dims.iter().filter(|p| !lod_dims.iter().any(|ld| excludes(p, ld))).cloned().collect()
    } else {
        let mut kept = Vec::new();
        for ld in lod_dims {
            if let Some(p) = outer_dims.iter().find(|p| same_lod_dim(p, ld)) {
                kept.push(p.clone());
            } else {
                let (_, rp) = resolve_lod_dim(semantic, ld, calc_alias)?;
                kept.push(rp);
            }
        }
        kept
    };

    let mut sub_projs: Vec<Rc<ResolvedProjection<'a>>> = target_dims;
    let next_ord = sub_projs.iter().filter_map(|p| p.def.ordinal).max().map(|m| m + 1).unwrap_or(0);

    let sub_val_proj: Rc<ResolvedProjection<'a>> = match calc_sql {
        None => {
            let uid = measure_uids.first().ok_or_else(|| Error::Resolution(format!("LOD \"{calc_alias}\" has no measure.")))?;
            let m = semantic
                .field_by_uid(uid, Some(FieldKind::Measure))
                .ok_or_else(|| Error::Resolution(format!("LOD \"{calc_alias}\" references unknown measure '{uid}'.")))?;
            let mut rp = ResolvedProjection::for_field(m);
            rp.def.alias = Some(target_proj.alias());
            rp.def.ordinal = Some(next_ord);
            Rc::new(rp)
        }
        Some(sql) => {
            let ms: Vec<&'a Field> = measure_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect();
            let ds: Vec<&'a Field> = dim_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension))).collect();
            let mut rp = ResolvedProjection::for_calc_typed(
                sql.clone(),
                target_proj.alias(),
                Some(next_ord),
                ms,
                ds,
                Some(CalcKind::PostAgg),
                false,
            );
            rp.def.calculation_data_type = target_proj.field.and_then(|f| f.data_type).map(|dt| dt.name().to_string());
            Rc::new(rp)
        }
    };
    sub_projs.push(sub_val_proj.clone());

    let (sub_filters, sub_tree, extra_where) = if is_exclude {
        select_lod_filters(q, Some(&target_proj), query_filters, Some(&lod_dim_ids), None)
    } else {
        select_lod_filters(q, Some(&target_proj), query_filters, None, Some(&lod_dim_ids))
    };

    let tag = if is_exclude { "excl" } else { "fix" };
    let sub_root = build_and_import_sub_graph(
        graph,
        semantic,
        universes,
        dialects,
        q,
        format!("{}-lod-{tag}-{}", q.def.name.clone().unwrap_or_default(), calc_alias),
        sub_projs,
        sub_filters,
        sub_tree,
        extra_where,
        &[],
    )?;

    let main_root = ensure_root_merge(graph, q);
    let preserve_filters = query_filters != LodQueryFilters::Apply && !q.filters.is_empty();
    if cleanup_placeholder_holders(graph, target_proj.pid, &holder_nodes, preserve_filters) {
        graph.nodes[main_root].join_type = "inner".into();
    }
    graph.add_edge(sub_root, main_root);
    graph.nodes[main_root]
        .field_refs
        .insert(RefKey::Proj(target_proj.pid), Reference::Node { entity: Entity::Proj(sub_val_proj), node: sub_root });
    Ok(())
}

// ------------------------------------------------ 3. LodSpec::FixedRollup (Sub-mode 3)

fn apply_fixed_rollup<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    spec: &LodSpec,
) -> Result<()> {
    let LodSpec::FixedRollup {
        field_id,
        calc_alias,
        fixed_dims,
        measure_uids,
        outer_sql,
        outer_dim_uids,
        outer_measure_uids,
        query_filters,
    } = spec
    else {
        return Ok(());
    };

    let holder_nodes: Vec<NodeId> = graph
        .live()
        .filter(|n| n.kind == NodeKind::Aggregation && n.projections.iter().any(|p| p.field().map(|f| f.id == *field_id).unwrap_or(false)))
        .map(|n| n.id)
        .collect();

    let Some(placeholder) = q.projections.iter().find(|p| p.field_id() == Some(*field_id)).cloned() else {
        return Ok(());
    };

    let outer_dims: Vec<Rc<ResolvedProjection<'a>>> =
        q.projections.iter().filter(|p| p.is_dimension() && !p.is_carried()).cloned().collect();

    // Resolve entity key dimensions `fixed_dims` (reusing matching `outer_dims` Rc if present).
    let mut entity_dim_fields: Vec<&'a Field> = Vec::new();
    let mut entity_dim_projs: Vec<Rc<ResolvedProjection<'a>>> = Vec::new();
    let mut next_ord = outer_dims.iter().filter_map(|p| p.def.ordinal).max().map(|m| m + 1).unwrap_or(0);
    for ld in fixed_dims {
        let (f, rp_rc) = resolve_lod_dim(semantic, ld, calc_alias)?;
        entity_dim_fields.push(f);
        if let Some(existing) = outer_dims.iter().find(|p| same_lod_dim(p, ld)) {
            entity_dim_projs.push(existing.clone());
        } else {
            let mut rp = (*rp_rc).clone_shallow();
            rp.def.ordinal = Some(next_ord);
            next_ord += 1;
            entity_dim_projs.push(Rc::new(rp));
        }
    }
    let entity_dim_ids: Vec<Id> = entity_dim_fields.iter().map(|f| f.id).collect();

    // ---- CTE 1: entity totals at `fixed_dims` alone (`WHERE <fixed_dims> IS NOT NULL`) ----
    let mut cte1_projs = entity_dim_projs.clone();
    for uid in measure_uids {
        let m = semantic
            .field_by_uid(uid, Some(FieldKind::Measure))
            .ok_or_else(|| Error::Resolution(format!("LOD \"{calc_alias}\" references unknown measure '{uid}'.")))?;
        let mut rp = ResolvedProjection::for_field(m);
        rp.def.ordinal = Some(next_ord);
        next_ord += 1;
        cte1_projs.push(Rc::new(rp));
    }
    let (cte1_filters, cte1_tree, cte1_ew) = select_lod_filters(q, Some(&placeholder), *query_filters, None, Some(&entity_dim_ids));
    let entity_root = build_and_import_sub_graph(
        graph,
        semantic,
        universes,
        dialects,
        q,
        format!("{}-lod-ent-{}", q.def.name.clone().unwrap_or_default(), calc_alias),
        cte1_projs,
        cte1_filters,
        cte1_tree,
        cte1_ew,
        &entity_dim_fields,
    )?;
    let key_pids: Vec<usize> = entity_dim_projs.iter().map(|p| p.pid).collect();

    // ---- CTE 2: participating `(query_dims, fixed_dims)` pairs from the fact universe ----
    let mut part_projs = outer_dims.clone();
    for ep in &entity_dim_projs {
        if !part_projs.iter().any(|p| p.pid == ep.pid) {
            part_projs.push(ep.clone());
        }
    }
    let part_filters: Vec<Rc<ResolvedFilter<'a>>> = q.filters.iter().filter(|f| f.is_dimension()).cloned().collect();
    let part_fids: Vec<usize> = part_filters.iter().map(|f| f.fid).collect();
    let part_tree = prune_filled_tree(&q.tree, &part_fids)
        .unwrap_or_else(|| FilledTree::Group("and".into(), part_fids.iter().map(|&fid| FilledTree::Leaf(fid)).collect()));

    // Collect participating `(query_dims, fixed_dims)` pairs from every fact universe
    // that holds any measure referenced by this `lod: fixed` rollup, so cross-fact
    // formulas (e.g. Store + Catalog) include customers active in either fact.
    let part_req_dims: Vec<&'a Field> =
        part_projs.iter().filter_map(|p| p.field).chain(part_filters.iter().flat_map(|f| f.fields())).collect();
    let mut part_bases: Vec<std::sync::Arc<crate::universe::Base<'a>>> = Vec::new();
    let earlier = crate::visitors::temporal::earlier_spans(q, &graph.dialect, &part_filters);
    let measure_fields: Vec<&'a Field> = measure_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect();
    for m in &measure_fields {
        if part_bases.iter().any(|b| b.has_measure(m.id)) {
            continue;
        }
        let cands: Vec<_> = universes
            .bases
            .iter()
            .filter(|u| u.datasource.id == graph.datasource.id && u.has_measure(m.id) && part_req_dims.iter().all(|d| u.has_field(d.id)))
            .cloned()
            .collect();
        if !cands.is_empty() {
            let sorted = sort_for_max_hints_and_dims(cands, &[*m], &part_req_dims, &q.hints, &part_filters, &earlier, semantic);
            if !part_bases.iter().any(|b| b.identity() == sorted[0].identity()) {
                part_bases.push(sorted[0].clone());
            }
        }
    }

    let part_root = if part_bases.len() == 1 {
        let base = part_bases.remove(0);
        let pid = create_agg_node(graph, semantic, q, base, part_projs, part_filters)?;
        graph.nodes[pid].filter_tree = Some(part_tree);
        graph.nodes[pid].should_group_by = Some(true);
        graph.nodes[pid].purpose = Some("lod_participants");
        pid
    } else if part_bases.len() > 1 {
        let mut merge_node = Node::merge(part_projs.clone(), vec![], graph.dialect.final_pass_measure_join_type().to_string());
        merge_node.should_group_by = Some(false);
        merge_node.purpose = Some("lod_participants");
        let mid = graph.add_node(merge_node);
        for base in part_bases {
            let pid = create_agg_node(graph, semantic, q, base, part_projs.clone(), part_filters.clone())?;
            graph.nodes[pid].filter_tree = Some(part_tree.clone());
            graph.nodes[pid].should_group_by = Some(true);
            graph.nodes[pid].purpose = Some("lod_participants_branch");
            graph.add_edge(pid, mid);
        }
        mid
    } else {
        let pid = build_and_import_sub_graph(
            graph,
            semantic,
            universes,
            dialects,
            q,
            format!("{}-lod-part-{}", q.def.name.clone().unwrap_or_default(), calc_alias),
            part_projs,
            part_filters,
            part_tree,
            vec![],
            &[],
        )?;
        graph.nodes[pid].should_group_by = Some(true);
        graph.nodes[pid].purpose = Some("lod_participants");
        pid
    };

    // ---- Outer rollup (`re_agg` Merge): `participants LEFT JOIN entity_totals ON <plain =>` ----
    let outer_m_fields: Vec<&'a Field> =
        outer_measure_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect();
    let outer_d_fields: Vec<&'a Field> =
        outer_dim_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension))).collect();

    let mut re_agg_calc = ResolvedProjection::for_calc_typed(
        outer_sql.clone(),
        placeholder.alias(),
        placeholder.def.ordinal,
        outer_m_fields.clone(),
        outer_d_fields.clone(),
        Some(CalcKind::PostAgg),
        false,
    );
    re_agg_calc.def.calculation_data_type = placeholder.field.and_then(|f| f.data_type).map(|dt| dt.name().to_string());
    re_agg_calc.def.hidden = placeholder.def.hidden;
    let re_agg_calc = Rc::new(re_agg_calc);

    let mut re_agg_projs = outer_dims.clone();
    re_agg_projs.push(re_agg_calc.clone());
    let mut re_agg_node = Node::merge(re_agg_projs, vec![], "left".to_string());
    re_agg_node.should_group_by = Some(!outer_dims.is_empty());
    re_agg_node.purpose = Some("lod_fixed_rollup");
    let re_agg = graph.add_node(re_agg_node);
    graph.add_edge(part_root, re_agg);
    graph.add_strategy_edge(
        Strategy { node: entity_root, kind: StrategyKind::LodEntityJoin { key_pids, query_filters: *query_filters } },
        re_agg,
    );

    let mut calc_sources = Vec::new();
    for d in &outer_d_fields {
        if let Some(pp) = graph.nodes[part_root].projections.iter().find(|p| p.field().map(|f| f.id == d.id).unwrap_or(false)) {
            calc_sources.push(Reference::Node { entity: Entity::Proj(pp.proj.clone()), node: part_root });
        }
    }
    for m in &outer_m_fields {
        if let Some(ep) = graph.nodes[entity_root].projections.iter().find(|p| p.field().map(|f| f.id == m.id).unwrap_or(false)) {
            calc_sources.push(Reference::Node { entity: Entity::Proj(ep.proj.clone()), node: entity_root });
        }
    }
    graph.nodes[re_agg].field_refs.insert(
        RefKey::Proj(re_agg_calc.pid),
        Reference::Multi {
            entity: Entity::Proj(re_agg_calc.clone()),
            expression: Some(MultiExpr::Calc(re_agg_calc.clone())),
            sources: calc_sources,
        },
    );

    let main_root = ensure_root_merge(graph, q);
    cleanup_placeholder_holders(graph, placeholder.pid, &holder_nodes, false);
    graph.add_edge(re_agg, main_root);
    graph.nodes[main_root]
        .field_refs
        .insert(RefKey::Proj(placeholder.pid), Reference::Node { entity: Entity::Proj(re_agg_calc), node: re_agg });
    Ok(())
}

// ------------------------------------------------ 4. LodSpec::FixedEntity (Sub-mode 1)

fn apply_fixed_entity<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    spec: &LodSpec,
) -> Result<()> {
    let LodSpec::FixedEntity { field_id, calc_alias, fixed_dims, measure_uids, dim_uids, entity_sql, query_filters } = spec else {
        return Ok(());
    };

    // Every live Aggregation / Query node projecting `syndir:lod_...`.
    let consumers: Vec<NodeId> = graph
        .live()
        .filter(|n| {
            matches!(n.kind, NodeKind::Aggregation | NodeKind::Query)
                && n.projections.iter().any(|p| p.field().map(|f| f.id == *field_id).unwrap_or(false))
        })
        .map(|n| n.id)
        .collect();
    if consumers.is_empty() {
        return Ok(());
    }

    let owner = q.projections.iter().find(|p| p.field_id() == Some(*field_id)).cloned();

    let mut entity_dim_fields: Vec<&'a Field> = Vec::new();
    let mut sub_projs: Vec<Rc<ResolvedProjection<'a>>> = Vec::new();
    let mut next_ord = 0i64;
    for ld in fixed_dims {
        let (f, rp_rc) = resolve_lod_dim(semantic, ld, calc_alias)?;
        entity_dim_fields.push(f);
        let mut rp = (*rp_rc).clone_shallow();
        rp.def.ordinal = Some(next_ord);
        next_ord += 1;
        sub_projs.push(Rc::new(rp));
    }
    let key_pids: Vec<usize> = sub_projs.iter().map(|p| p.pid).collect();
    let entity_dim_ids: Vec<Id> = entity_dim_fields.iter().map(|f| f.id).collect();

    let ms: Vec<&'a Field> = measure_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect();
    let ds: Vec<&'a Field> = dim_uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension))).collect();
    let mut val_calc =
        ResolvedProjection::for_calc_typed(entity_sql.clone(), calc_alias.clone(), Some(next_ord), ms, ds, Some(CalcKind::PostAgg), false);
    val_calc.def.calculation_data_type = owner.as_ref().and_then(|o| o.field).and_then(|f| f.data_type).map(|dt| dt.name().to_string());
    let val_calc = Rc::new(val_calc);
    sub_projs.push(val_calc.clone());

    let (sub_filters, sub_tree, extra_where) = select_lod_filters(q, owner.as_ref(), *query_filters, None, Some(&entity_dim_ids));
    let entity_root = build_and_import_sub_graph(
        graph,
        semantic,
        universes,
        dialects,
        q,
        format!("{}-lod-ent-{}", q.def.name.clone().unwrap_or_default(), calc_alias),
        sub_projs,
        sub_filters,
        sub_tree,
        extra_where,
        &entity_dim_fields,
    )?;
    graph.nodes[entity_root].purpose = Some("lod_entity");

    for nid in consumers {
        let matching_pids: Vec<usize> = graph.nodes[nid]
            .projections
            .iter()
            .filter(|p| p.field().map(|f| f.id == *field_id).unwrap_or(false))
            .map(|p| p.proj.pid)
            .collect();
        graph.add_strategy_edge(
            Strategy { node: entity_root, kind: StrategyKind::LodEntityJoin { key_pids: key_pids.clone(), query_filters: *query_filters } },
            nid,
        );
        for pid in matching_pids {
            graph.nodes[nid]
                .field_refs
                .insert(RefKey::Proj(pid), Reference::Node { entity: Entity::Proj(val_calc.clone()), node: entity_root });
        }
    }
    Ok(())
}
