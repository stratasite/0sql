//! Rails `Planner::Universe::Resolver`: which universes answer the query,
//! and the DAG that composes them.

use crate::dag::{Graph, Node, NodeKind};
use crate::pruner::{prune_to_minimum, prune_to_minimum_saying, sort_for_max_hints_and_dims, sort_paths_for_max_hints_and_dims};
use crate::resolved::{ResolvedProjection, ResolvedQuery};
use crate::universe::{Base, Model, Universes};
use crate::{Error, Result};
use std::rc::Rc;
use std::sync::Arc;
use zsql_dialect::Dialects;
use zsql_semantic::{Field, FieldKind, Id, SemanticModel};
use zsql_spec::{CalcKind, DecoratorKind};

fn uniq_fields(fields: Vec<&Field>) -> Vec<&Field> {
    let mut out: Vec<&Field> = Vec::new();
    for f in fields {
        if !out.iter().any(|o| o.id == f.id) {
            out.push(f);
        }
    }
    out
}

pub fn stage_tree_fields<'a>(trees: &[crate::resolved::StageTree<'a>], kind: FieldKind) -> Vec<&'a Field> {
    fn walk<'a>(t: &crate::resolved::StageTree<'a>, kind: FieldKind, out: &mut Vec<&'a Field>) {
        match t {
            crate::resolved::StageTree::Group(_, kids) => kids.iter().for_each(|k| walk(k, kind, out)),
            crate::resolved::StageTree::Leaf(sf) => {
                for leaf in std::iter::once(&sf.target).chain(sf.others.iter()) {
                    if let crate::resolved::StageLeaf::Field(f) = leaf {
                        if f.kind == kind && !out.iter().any(|x| x.id == f.id) {
                            out.push(*f);
                        }
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for t in trees {
        walk(t, kind, &mut out);
    }
    out
}

pub fn measures<'a>(semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Vec<&'a Field> {
    let mut uids: Vec<&str> = Vec::new();
    for p in q.projections.iter().filter(|p| !p.is_calculation() && p.is_measure()) {
        uids.push(p.def.field_uid.as_deref().unwrap_or(""));
    }
    for f in &q.filters {
        uids.extend(f.fields().filter(|x| x.is_measure()).map(|x| x.uid.as_str()));
    }
    for m in
        stage_tree_fields(&q.stage2_filters, FieldKind::Measure).into_iter().chain(stage_tree_fields(&q.stage3_filters, FieldKind::Measure))
    {
        uids.push(m.uid.as_str());
    }
    for p in q.projections.iter().filter(|p| p.is_calculation()) {
        for u in &p.def.measure_refs {
            uids.push(u);
        }
    }
    let mut seen = std::collections::HashSet::new();
    uids.retain(|u| seen.insert(*u));
    uniq_fields(uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure))).collect())
}

pub fn dimensions<'a>(semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Vec<&'a Field> {
    let mut uids: Vec<&str> = Vec::new();
    for p in q.projections.iter().filter(|p| !p.is_calculation() && !p.is_carried() && p.is_dimension()) {
        uids.push(p.def.field_uid.as_deref().unwrap_or(""));
    }
    for f in &q.filters {
        uids.extend(f.fields().filter(|x| x.is_dimension()).map(|x| x.uid.as_str()));
    }
    for d in stage_tree_fields(&q.stage1_alias_filters, FieldKind::Dimension) {
        uids.push(d.uid.as_str());
    }
    for p in q.projections.iter().filter(|p| p.is_calculation()) {
        for u in &p.def.dimension_refs {
            uids.push(u);
        }
    }
    let mut seen = std::collections::HashSet::new();
    uids.retain(|u| seen.insert(*u));
    uniq_fields(uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension))).collect())
}

/// How a resolution is constrained: a sub-plan levels dimensions loosely and
/// is pinned to the datasource that will execute it.
#[derive(Debug, Clone)]
pub struct Options<'a> {
    pub auto_level_dims: bool,
    pub datasource: Option<&'a zsql_semantic::Datasource>,
    pub required_dims: Vec<&'a Field>,
    /// Fold the query-level segments' key dimensions into universe selection.
    pub segment_keys: bool,
    /// True when the query carries Rule 4c auto-include sub-plans that will
    /// attach to a root `Merge`.
    pub has_auto_includes: bool,
}

impl<'a> Default for Options<'a> {
    fn default() -> Self {
        Options { auto_level_dims: false, datasource: None, required_dims: vec![], segment_keys: true, has_auto_includes: false }
    }
}

pub fn resolve<'a>(
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
) -> Result<Graph<'a>> {
    resolve_with(semantic, universes, dialects, q, &Options::default())
}

pub fn resolve_with<'a>(
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    opts: &Options<'a>,
) -> Result<Graph<'a>> {
    let segment_keys = if opts.segment_keys { q.query_level_key_dimensions() } else { vec![] };
    match resolve_inner(semantic, universes, dialects, q, opts, &segment_keys) {
        Err(Error::Resolution(msg)) if !segment_keys.is_empty() => {
            // Re-resolve without the keys: when that works, the segments are to blame.
            let without = Options { segment_keys: false, ..opts.clone() };
            match resolve_inner(semantic, universes, dialects, q, &without, &[]) {
                Ok(_) => {
                    let names: Vec<String> =
                        q.query_level_links().iter().filter_map(|(sid, _)| q.segment(*sid)).map(|s| s.name()).collect();
                    let keys: Vec<String> = segment_keys.iter().map(|k| k.name.clone()).collect();
                    Err(Error::Resolution(format!(
                        "Segment {} cannot be applied to the query \"{}\": key dimension {} is not reachable together with the query's fields. Apply the segment to specific measures instead, or re-key it on a dimension every field can reach.",
                        names.join(", "),
                        q.def.name.clone().unwrap_or_default(),
                        keys.join(", ")
                    )))
                }
                Err(_) => Err(Error::Resolution(msg)),
            }
        }
        other => other,
    }
}

fn resolve_inner<'a>(
    semantic: &'a SemanticModel,
    universes: &Universes<'a>,
    dialects: &Dialects,
    q: &ResolvedQuery<'a>,
    opts: &Options<'a>,
    segment_keys: &[&'a Field],
) -> Result<Graph<'a>> {
    if q.projections.is_empty() {
        return Err(Error::Resolution("At least one projection required".into()));
    }
    if q.is_segment() && q.projections.iter().all(|p| !(p.is_dimension() && !p.is_calculation() && !p.def.is_expansion())) {
        return Err(Error::Resolution("Query is not valid: a segment needs key dimensions".into()));
    }
    let measures = measures(semantic, q);
    let mut dimensions = dimensions(semantic, q);
    for d in opts.required_dims.iter().chain(segment_keys.iter()) {
        if !dimensions.iter().any(|x| x.id == d.id) {
            dimensions.push(d);
        }
    }
    let dim_ids: Vec<Id> = dimensions.iter().map(|f| f.id).collect();
    let msr_ids: Vec<Id> = measures.iter().map(|f| f.id).collect();
    let ds_ids = universes.datasources_with_all_measures(semantic, &measures);
    if ds_ids.is_empty() {
        let names: Vec<&str> = measures.iter().map(|m| m.name.as_str()).collect();
        return Err(Error::Resolution(format!(
            "the measures are not all in one datasource, and a query plans against one: {}",
            names.join(", ")
        )));
    }

    let candidates: Vec<Arc<Base<'a>>> = universes
        .bases
        .iter()
        .filter(|u| {
            if dimensions.is_empty() {
                ds_ids.contains(&u.datasource.id) && u.any_measures(&msr_ids)
            } else if measures.is_empty() {
                u.all_dimensions(&dim_ids)
            } else if opts.auto_level_dims {
                // A compound's reference aggregates at whatever subset of the
                // dimensions its universe reaches, possibly none.
                ds_ids.contains(&u.datasource.id) && u.any_measures(&msr_ids)
            } else {
                ds_ids.contains(&u.datasource.id) && u.all_dimensions(&dim_ids) && u.any_measures(&msr_ids)
            }
        })
        .filter(|u| opts.datasource.map(|d| d.id == u.datasource.id).unwrap_or(true))
        .cloned()
        .collect();
    if candidates.is_empty() {
        if let Some(d) = opts.datasource {
            return Err(Error::Resolution(format!("No universe can resolve the query within datasource {}.", d.name)));
        }
    }

    let dim_filters: Vec<_> = q.filters.iter().filter(|f| f.is_dimension()).cloned().collect();
    // The spans the comparisons move the date filters to, which a
    // partitioned table has to hold as well. Read with the first
    // candidate's dialect: only its week start can matter here.
    let earlier = match candidates.first().map(|u| dialects.get(&u.datasource.adapter)).transpose()? {
        Some(d) if crate::visitors::temporal::has_comparison(q) => crate::visitors::temporal::earlier_spans(q, &d, &dim_filters),
        _ => vec![],
    };
    let chosen = {
        let _t = crate::profile::span("resolve.rank");
        let sorted = sort_for_max_hints_and_dims(candidates, &measures, &dimensions, &q.hints, &dim_filters, &earlier, semantic);
        // Picked by the measures alone; the refusal still names the
        // dimensions asked for, each with the tables that hold it.
        let said: Vec<String> = dimensions
            .iter()
            .map(|d| {
                let on: Vec<&str> =
                    semantic.tables().iter().filter(|t| semantic.expression_for(t.id, d.id).is_some()).map(|t| t.name.as_str()).collect();
                if on.is_empty() {
                    d.name.clone()
                } else {
                    format!("{} ({})", d.name, on.join(", "))
                }
            })
            .collect();
        prune_to_minimum_saying(sorted, &measures, &[], &said)?
    };

    let datasource = chosen[0].datasource;
    // The datasource's week start lies over the dialect's, and the
    // query's own settings over both.
    let week_start = datasource.week_start_day.as_ref().map(|w| serde_json::Value::String(w.clone()));
    let dialect = dialects
        .get(&datasource.adapter)?
        .with_overrides(week_start.iter().map(|w| ("week_start_day", w)).chain(q.def.db_settings.iter().map(|(k, v)| (k.as_str(), v))));
    let mut graph = Graph::new(datasource, dialect);
    if crate::visitors::temporal::has_comparison(q) {
        warn_earlier_outside(&mut graph, semantic, q, &chosen, &dim_filters, &earlier);
    }

    if chosen.len() == 1 && can_inline_single_universe(q, semantic, &chosen[0], &measures, opts.has_auto_includes) {
        let kind = if q.has_measures() || q.calculations_with_measures() { NodeKind::Aggregation } else { NodeKind::Query };
        let u = &chosen[0];
        let (projections, filters) = if opts.auto_level_dims {
            // Level the node to the universe: what it cannot reach drops out.
            (
                q.projections
                    .iter()
                    .filter(|p| {
                        p.field.map(|f| u.has_field(f.id)).unwrap_or(false)
                            || p.is_carried()
                            || (p.is_calculation() && p.field_refs.iter().all(|f| u.has_field(f.id)))
                    })
                    .cloned()
                    .collect(),
                leveled_filters(u, q)?,
            )
        } else {
            (q.projections.clone(), q.filters.clone())
        };
        let node = Node::with_universe(kind, u.clone(), projections, filters);
        let id = graph.add_node(node);
        set_subtrees(&mut graph, id, semantic, q)?;
    } else {
        let merge_filters = q.filters.iter().filter(|f| f.is_measure() && graph.dialect.final_measure_filter()).cloned().collect();
        let merge = Node::merge(q.output_projections(), merge_filters, graph.dialect.final_pass_measure_join_type().to_string());
        let to = graph.add_node(merge);

        let pushdown: Vec<Rc<ResolvedProjection<'a>>> = q.projections.iter().filter(|c| pushable(c)).cloned().collect();
        let mut pushed: Vec<usize> = Vec::new();

        // A synthetic measure, one the planner laid over the model for this
        // query, is mapped on every table that reaches its dimensions, so
        // several of the chosen universes may hold it. It
        // aggregates in one: a universe that also holds a projected model
        // measure, else the first that holds it.
        let model_measures: Vec<Id> = q
            .projections
            .iter()
            .filter(|p| !p.is_calculation() && p.is_measure() && !p.field.map(|f| semantic.is_layer_field(f.id)).unwrap_or(false))
            .filter_map(|p| p.field_id())
            .collect();
        let host_of = |f: &Field| -> Option<String> {
            chosen
                .iter()
                .find(|u| u.has_field(f.id) && model_measures.iter().any(|m| u.has_field(*m)))
                .or_else(|| chosen.iter().find(|u| u.has_field(f.id)))
                .map(|u| u.identity().to_string())
        };

        for u in &chosen {
            let mut projections: Vec<Rc<ResolvedProjection<'a>>> = q
                .projections
                .iter()
                .filter(|p| !p.is_calculation())
                .filter(|p| p.field.map(|f| u.has_field(f.id)).unwrap_or(false) || p.is_carried())
                .filter(|p| match p.field.filter(|f| semantic.is_layer_field(f.id)) {
                    Some(f) => host_of(f) == Some(u.identity().to_string()),
                    None => true,
                })
                .cloned()
                .collect();

            // Dimension calculations this universe can evaluate are computed
            // here, as derived dimensions.
            let local_calcs: Vec<Rc<ResolvedProjection<'a>>> = pushdown.iter().filter(|c| resolvable_in(u, c, q)).cloned().collect();
            for c in &local_calcs {
                if !pushed.contains(&c.pid) {
                    pushed.push(c.pid);
                }
            }
            projections.extend(local_calcs.iter().cloned());

            // Materialize every field the merge-level calculations reference
            // that this universe resolves, so the merge reads it as a column.
            let merge_calcs: Vec<&Rc<ResolvedProjection<'a>>> =
                q.projections.iter().filter(|p| p.is_calculation() && !local_calcs.iter().any(|l| l.pid == p.pid)).collect();
            let ref_uids: Vec<&str> =
                merge_calcs.iter().flat_map(|c| c.def.measure_refs.iter().chain(c.def.dimension_refs.iter()).map(String::as_str)).collect();
            let calc_measures = calculation_fields(semantic, q, FieldKind::Measure);
            let calc_dimensions = calculation_fields(semantic, q, FieldKind::Dimension);
            for f in calc_measures.iter().chain(calc_dimensions.iter()) {
                if ref_uids.contains(&f.uid.as_str())
                    && u.has_field(f.id)
                    && !projections.iter().any(|p| p.field_id() == Some(f.id) && !p.is_filtered() && !p.has_lod())
                {
                    let mut rp = ResolvedProjection::for_field(f);
                    rp.def.ordinal = Some((projections.len() as i64 - 1).max(0));
                    projections.push(Rc::new(rp));
                }
            }
            // Measure filters (including Stage-2/3 mixed ORs) not cleanly projected get a column in the child.
            // A comparison of two measures reads both, from whichever
            // universes hold them, at the merge.
            for f in q.filters.iter().filter(|f| f.is_measure()) {
                for m in f.fields().filter(|m| m.is_measure() && u.has_field(m.id)) {
                    let clean = |p: &Rc<ResolvedProjection<'a>>| {
                        p.field_id() == Some(m.id) && p.def.decorators.is_empty() && !p.is_filtered() && !p.has_lod()
                    };
                    let projected = q.projections.iter().any(clean) || (f.is_comparison() && projections.iter().any(clean));
                    if !projected {
                        projections.push(Rc::new(ResolvedProjection::for_field(m)));
                    }
                }
            }
            for m in stage_tree_fields(&q.stage2_filters, FieldKind::Measure)
                .into_iter()
                .chain(stage_tree_fields(&q.stage3_filters, FieldKind::Measure))
            {
                if u.has_field(m.id) {
                    let clean = |p: &Rc<ResolvedProjection<'a>>| {
                        p.field_id() == Some(m.id) && p.def.decorators.is_empty() && !p.is_filtered() && !p.has_lod()
                    };
                    if !projections.iter().any(clean) {
                        projections.push(Rc::new(ResolvedProjection::for_field(m)));
                    }
                }
            }
            // A child applies a filter only when it reads every side of it.
            let filters = q
                .filters
                .iter()
                .filter(|f| f.fields().all(|x| u.has_field(x.id)) && (f.is_dimension() || graph.dialect.intermediate_measure_filter()))
                .cloned()
                .collect();
            let node = Node::with_universe(NodeKind::Aggregation, u.clone(), projections, filters);
            let from = graph.add_node(node);
            set_subtrees(&mut graph, from, semantic, q)?;
            graph.add_edge(from, to);
        }

        if let Some(c) = pushdown.iter().find(|c| !pushed.contains(&c.pid)) {
            return Err(Error::Resolution(format!(
                "Calculation \"{}\" references dimensions that no single universe resolves together, so it cannot be computed.",
                c.alias()
            )));
        }
    }
    Ok(graph)
}

/// The filters a leveled node keeps: those its universe reaches. A
/// comparison it reaches one side of cannot be applied by halves, and
/// dropping it would answer a different question, so it refuses.
fn leveled_filters<'a>(u: &Arc<Base<'a>>, q: &ResolvedQuery<'a>) -> Result<Vec<Rc<crate::resolved::ResolvedFilter<'a>>>> {
    let mut out = Vec::new();
    for f in &q.filters {
        let reached: Vec<bool> = f.fields().map(|x| u.has_field(x.id)).collect();
        if reached.iter().all(|r| *r) {
            out.push(f.clone());
        } else if reached.iter().any(|r| *r) {
            let names: Vec<&str> = f.fields().map(|x| x.name.as_str()).collect();
            return Err(Error::Resolution(format!(
                "The filter comparing {} cannot be applied where {} is aggregated: {} reaches only some of those fields.",
                names.join(" with "),
                q.def.name.clone().unwrap_or_else(|| "a component".into()),
                u.root.name
            )));
        }
    }
    Ok(out)
}

/// Measures (or dimensions) named by calculations, in reference order, unique.
fn calculation_fields<'a>(semantic: &'a SemanticModel, q: &ResolvedQuery<'a>, kind: FieldKind) -> Vec<&'a Field> {
    let uids: Vec<&String> = q
        .projections
        .iter()
        .filter(|p| p.is_calculation())
        .flat_map(|p| if kind == FieldKind::Measure { p.def.measure_refs.iter() } else { p.def.dimension_refs.iter() })
        .collect();
    uniq_fields(uids.iter().filter_map(|u| semantic.field_by_uid(u, Some(kind))).collect())
}

/// A `CalcKind::Dimension` calculation pushes into child query/aggregation nodes.
fn pushable(c: &Rc<ResolvedProjection<'_>>) -> bool {
    c.is_calculation() && c.is_dimension()
}

/// The universe reaches every field the calculation reads (transitively through
/// peer `CalcKind::Dimension` calculations).
fn resolvable_in<'a>(u: &Arc<Base<'a>>, c: &Rc<ResolvedProjection<'a>>, q: &ResolvedQuery<'a>) -> bool {
    fn collect<'a>(c: &ResolvedProjection<'a>, q: &ResolvedQuery<'a>, out: &mut Vec<&'a Field>, seen: &mut Vec<usize>) {
        if seen.contains(&c.pid) {
            return;
        }
        seen.push(c.pid);
        out.extend(c.field_refs.iter().copied());
        for r in &c.def.projection_refs {
            if let Some(peer) = q.projections.iter().find(|p| p.pid != c.pid && p.match_alias(r)) {
                if let Some(f) = peer.field {
                    out.push(f);
                } else if peer.is_calculation() {
                    collect(peer, q, out, seen);
                }
            }
        }
    }
    let mut fields = Vec::new();
    let mut seen = Vec::new();
    collect(c, q, &mut fields, &mut seen);
    fields.iter().all(|f| u.has_field(f.id))
}

/// Whether a single-universe query can inline its `PostAgg` calculations directly
/// into the single `SELECT` (avoiding a redundant `Merge` CTE).
///
/// Queries without `PostAgg` calculations always take the single-node path (and
/// grain/decorator visitors introduce a `Merge` on demand). Queries with a
/// `PostAgg` calculation inline when no visitor or window requires a `Merge`.
fn can_inline_single_universe<'a>(
    q: &ResolvedQuery<'a>,
    semantic: &'a SemanticModel,
    u: &Arc<Base<'a>>,
    measures: &[&'a Field],
    has_auto_includes: bool,
) -> bool {
    if !q.stage2_filters.is_empty() || !q.stage3_filters.is_empty() {
        return false;
    }
    let has_postagg = q.projections.iter().any(|p| p.is_calculation() && p.def.calc_kind == Some(CalcKind::PostAgg));
    if !has_postagg {
        return true;
    }
    if has_auto_includes {
        return false;
    }
    // Any OVER (...) window inside a calculation requires a Merge.
    for p in q.projections.iter().filter(|p| p.is_calculation()) {
        if let Some(sql) = p.def.sql.as_deref() {
            if zsql_spec::expr::analyze_aggregates(sql, &[], "\"@exp\"").1 {
                return false;
            }
        }
    }
    // Any post-aggregation decorator, measure-level segment link, or projection-level
    // filter requires a Merge (so segment_fork can fork cleanly).
    for p in &q.projections {
        if !p.links.is_empty() || p.is_filtered() || p.has_lod() {
            return false;
        }
        if p.def.decorators.iter().any(|d| matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize))
        {
            return false;
        }
    }
    // Any measure with semantic grain rules or compound measure references requires a Merge.
    for m in measures {
        if m.has_grain_rules() {
            return false;
        }
        if let Some(exp) = semantic.expression_for(u.root.id, m.id) {
            if !exp.measure_ref_ids.is_empty() {
                return false;
            }
        }
    }
    true
}

/// Rails `Dag.set_subtrees_and_tables`.
pub fn set_subtrees<'a>(graph: &mut Graph<'a>, id: usize, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Result<()> {
    let _t = crate::profile::span("resolve.subtrees");
    let node = &graph.nodes[id];
    let base = node.universe.clone().expect("query node has a universe");
    let measures = node.measures();
    let mut dimensions = node.dimensions();
    if (node.purpose.is_none() || node.purpose == Some("temporal")) && node.owner.is_none() {
        for d in stage_tree_fields(&q.stage1_alias_filters, FieldKind::Dimension) {
            if base.has_field(d.id) && !dimensions.iter().any(|x| x.id == d.id) {
                dimensions.push(d);
            }
        }
    }
    let sorted = sort_paths_for_max_hints_and_dims(semantic, base, &measures, &dimensions, &q.hints);
    graph.nodes[id].subtrees = prune_to_minimum(sorted, &measures, &dimensions)?;
    Ok(())
}

/// A comparison whose earlier period lies outside the range a chosen
/// table declares in its partitions plans as it is, with a warning: no
/// table that holds both periods could answer the query, or none was
/// asked for. Without a filter on the partition's date, the first
/// buckets' earlier periods lie before the range.
fn warn_earlier_outside<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    chosen: &[Arc<Base<'a>>],
    filters: &[Rc<crate::resolved::ResolvedFilter<'a>>],
    earlier: &[crate::visitors::temporal::EarlierSpan],
) {
    use crate::dag::Warning;
    let range = |p: &zsql_semantic::Partition| {
        let v = p.filter_value.as_deref().unwrap_or("");
        match p.filter_value_end.as_deref() {
            Some(e) => format!("{} {v} and {e}", p.predicate.name()),
            None => format!("{} {v}", p.predicate.name()),
        }
    };
    let comparisons: Vec<String> = q
        .projections
        .iter()
        .filter(|p| p.def.decorators.iter().any(|d| d.kind == zsql_spec::DecoratorKind::Temporalize))
        .map(|p| p.alias())
        .collect();
    for u in chosen {
        let table = u.root();
        let dim = |p: &zsql_semantic::Partition| semantic.field(p.dimension_id);
        for (alias, part) in crate::pruner::earlier_outside(table, filters, earlier, semantic) {
            let Some(d) = dim(part) else { continue };
            graph.warn(
                Warning::new(
                    "comparison_outside_partition",
                    format!(
                        "The earlier period of {alias} lies outside what {} holds ({} {}), so it may be empty; no table that holds both periods could answer the query.",
                        table.name,
                        d.name,
                        range(part)
                    ),
                )
                .projection(alias)
                .field(d.uid.clone()),
            );
        }
        let dated = q.projections.iter().any(|p| p.field.map(|f| f.is_date()).unwrap_or(false));
        for part in crate::pruner::unbounded_date_partitions(table, filters, semantic).into_iter().filter(|_| dated) {
            let Some(d) = dim(part) else { continue };
            for alias in &comparisons {
                graph.warn(
                    Warning::new(
                        "comparison_outside_partition",
                        format!(
                            "{} holds only {} {}, so the earlier period of {alias} is empty for its first periods. Filter {} inside that range.",
                            table.name,
                            d.name,
                            range(part),
                            d.name
                        ),
                    )
                    .projection(alias.clone())
                    .field(d.uid.clone()),
                );
            }
        }
    }
}
