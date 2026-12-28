//! Rails `TemporalVisitor`: a measure compared to its value one period
//! earlier. A comparison node re-aggregates the measure with its date
//! filters shifted back and its date projections pushed forward, so the
//! two periods join on the same date column.

use crate::dag::Warning;
use crate::dag::{Filtered, Graph, MultiExpr, NodeId, NodeKind, Projected, Reference};
use crate::resolved::{ResolvedProjection, ResolvedQuery};
use crate::sql::dates::{self, Grain, Shift};
use crate::sql::expr::entity_gsub;
use crate::visitors::alias::SKIP_ALIAS_PREFIX;
use crate::visitors::grain::{create_agg_node, create_merge_node, grain_key};
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use zsql_semantic::{Field, Predicate, SemanticModel};
use zsql_spec::{Decorator, DecoratorKind};

pub fn run<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>) -> Result<()> {
    let node = graph.root();
    let measures: Vec<Projected<'a>> = graph.nodes[node]
        .projections
        .iter()
        .filter(|p| p.decorators().iter().any(|d| d.kind == DecoratorKind::Temporalize))
        .cloned()
        .collect();
    if measures.is_empty() {
        return Ok(());
    }
    // A comparison with nothing to move is NULL where the measure stands,
    // in the statement as it is.
    let (nulls, measures): (Vec<_>, Vec<_>) = measures.into_iter().partition(|mp| !has_earlier_period(graph, q, mp));
    for mp in &nulls {
        null_comparison(graph, semantic, q, mp, &temporalizer(mp));
    }
    if measures.is_empty() {
        return Ok(());
    }
    if !graph.nodes[node].is_merge() {
        let merge = create_merge_node(graph, q);
        graph.add_edge(node, merge);
    }
    for mp in measures {
        let r = graph.nodes[node].get_ref(mp.proj.pid, mp.proj.field_id()).cloned();
        if mp.is_calculation() {
            process_calculation(graph, semantic, q, &mp, node)?;
        } else if let Some(Reference::Multi { expression: Some(MultiExpr::Semantic(exp)), .. }) = r {
            process_compound(graph, semantic, q, &mp, node, exp)?;
        } else {
            process_table(graph, semantic, q, &mp)?;
        }
    }
    Ok(())
}

fn temporalizer(mp: &Projected) -> Decorator {
    mp.decorators().into_iter().find(|d| d.kind == DecoratorKind::Temporalize).cloned().expect("temporalizer")
}

fn is_previous(t: &Decorator) -> bool {
    t.str("transform") == Some("previous_period")
}

/// One comparison: its transform, and the date it is grouped by, which
/// decides how far it moves (`docs/previous-period.md`, "The comparison
/// date"). Every node cloned for the comparison moves by the same rules.
#[derive(Clone)]
struct Comparison<'a> {
    t: Decorator,
    /// The first projected date the measure is grouped by: the query's
    /// first date, unless the measure's lod leaves it out. None when the
    /// measure is one figure for the whole filtered period.
    date: Option<Rc<ResolvedProjection<'a>>>,
}

impl std::ops::Deref for Comparison<'_> {
    type Target = Decorator;
    fn deref(&self) -> &Decorator {
        &self.t
    }
}

/// The node an `lod: exclude` or `lod: fixed` measure is read from, a
/// coarser aggregation than the query's.
fn coarse_node(graph: &Graph, mp: &Projected) -> Option<NodeId> {
    match graph.nodes[graph.root()].field_refs.get(&crate::dag::RefKey::Proj(mp.proj.pid)) {
        Some(Reference::Node { node, .. }) if graph.nodes[*node].purpose != Some("lod_include") => Some(*node),
        _ => None,
    }
}

/// The first projected date `node` still groups by.
fn grouped_date<'a>(graph: &Graph<'a>, q: &ResolvedQuery<'a>, node: NodeId) -> Option<Rc<ResolvedProjection<'a>>> {
    q.projections.iter().filter(|p| p.field.map(|f| f.is_date()).unwrap_or(false)).find(|p| graph.nodes[node].has_proj(p.pid)).cloned()
}

/// The date `mp` is grouped by: what its own node groups by when it is
/// read from a coarser one, the query's first date otherwise.
fn comparison_date<'a>(graph: &Graph<'a>, q: &ResolvedQuery<'a>, mp: &Projected<'a>) -> Option<Rc<ResolvedProjection<'a>>> {
    match coarse_node(graph, mp) {
        Some(coarse) => grouped_date(graph, q, coarse),
        None => first_date(q).cloned(),
    }
}

/// Whether `mp` has an earlier period to compare with: a date it is
/// grouped by, or a date filter that reaches it (for `previous_period`,
/// one with a length). Only the filters on the measure's own nodes
/// count, not another measure's.
fn has_earlier_period<'a>(graph: &Graph<'a>, q: &ResolvedQuery<'a>, mp: &Projected<'a>) -> bool {
    if comparison_date(graph, q, mp).is_some() {
        return true;
    }
    let previous = is_previous(&temporalizer(mp));
    let movable = |f: &crate::resolved::ResolvedFilter| {
        f.is_date() && (!previous || (f.others.is_empty() && matches!(f.def.predicate, Predicate::Between | Predicate::Equals)))
    };
    let own = coarse_node(graph, mp)
        .or_else(|| graph.live().find(|n| n.purpose.is_none() && n.kind == NodeKind::Aggregation && n.has_proj(mp.proj.pid)).map(|n| n.id));
    match own {
        Some(n) => filters_under(graph, n).into_iter().any(movable),
        // A calculation reads measures from several nodes: any date
        // filter in the query counts.
        None => q.filters.iter().chain(q.projections.iter().flat_map(|p| p.filters.iter())).any(|f| movable(f)),
    }
}

/// The filters on `node` and on every node it reads.
fn filters_under<'g, 'a>(graph: &'g Graph<'a>, node: NodeId) -> Vec<&'g crate::resolved::ResolvedFilter<'a>> {
    let mut out: Vec<_> = graph.nodes[node].filters.iter().map(|f| &*f.filter).collect();
    for &i in &graph.nodes[node].inputs {
        out.extend(filters_under(graph, i));
    }
    out
}

/// A comparison with nothing to move: no date filter and no date
/// projected (for `previous_period`, no date filter with a length).
/// The earlier value cannot be told apart from the current one, so it
/// is NULL, and a warning says why.
fn null_comparison<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>, mp: &Projected<'a>, t: &Decorator) {
    let transform = t.str("transform").unwrap_or("");
    let how = match (is_previous(t), first_date(q).is_some()) {
        (true, _) => "a date filter with a length (between or =)",
        (false, true) => "a date filter, since its lod leaves out the projected date",
        (false, false) => "a date filter or a projected date",
    };
    graph.warn(
        Warning::new(
            "comparison_without_dates",
            format!("{} has no earlier period to compare with: {transform} needs {how}. The column is NULL.", mp.alias),
        )
        .projection(mp.alias.clone()),
    );
    let mut calc = (*q.static_calc(semantic, &mp.alias, "NULL")).clone_shallow();
    calc.set_source(Some(mp.proj.clone()));
    calc.def.decorators = mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Temporalize).cloned().collect();
    calc.def.order_by = mp.proj.def.order_by;
    let calc = Rc::new(calc);
    for n in graph.nodes.iter_mut().filter(|n| !n.removed && n.has_proj(mp.proj.pid)) {
        n.replace_projection(mp.proj.pid, calc.clone());
    }
}

fn unit(t: &Decorator) -> String {
    t.str("transform").unwrap_or("ERROR").split('_').next().unwrap_or("ERROR").to_string()
}

fn projected_grain(date: Option<&ResolvedProjection>) -> Option<String> {
    date?.def.decorators.iter().find(|d| d.kind == DecoratorKind::Truncate).and_then(|d| d.grain().map(str::to_string))
}

fn digest(name: &str, t: &Decorator) -> String {
    let prefix: String = t.transform_label().to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == '_').collect();
    format!("{}{}_{}", SKIP_ALIAS_PREFIX, prefix, &format!("{:x}", md5::compute(name.as_bytes()))[..9])
}

fn process_table<'a>(graph: &mut Graph<'a>, semantic: &'a SemanticModel, q: &ResolvedQuery<'a>, mp: &Projected<'a>) -> Result<()> {
    let t = Comparison { t: temporalizer(mp), date: comparison_date(graph, q, mp) };
    let field = mp.field().expect("measure field");
    // Support `temporalize` over `lod: include` (`re_agg` Merge with purpose `lod_include`):
    // clone & shift the inner sub-graph back one period and push projected dates forward.
    let root = graph.root();
    if let Some(Reference::Node { entity: crate::dag::Entity::Proj(re_calc), node: re_agg }) =
        graph.nodes[root].field_refs.get(&crate::dag::RefKey::Proj(mp.proj.pid)).cloned()
    {
        if graph.nodes[re_agg].purpose == Some("lod_include") {
            let prior_alias = digest(&format!("{}|lod_inc", mp.alias), &t);
            let (shifted, shifted_calc) = shifted_lod_include(graph, semantic, q, re_agg, &t, &prior_alias)?;
            graph.add_edge(shifted, root);
            let sql = if t.bool("percent_change", false) {
                format!(
                    "( ([{}]) - ([{}]) ) /\n\t\t({})",
                    re_calc.alias(),
                    prior_alias,
                    graph.dialect.null_if_zero(&format!("[{}]*1.00", prior_alias))?
                )
            } else {
                format!("[{}]", prior_alias)
            };
            let mut final_calc = (*q.static_calc(semantic, &mp.alias, &sql)).clone_shallow();
            final_calc.set_source(Some(mp.proj.clone()));
            final_calc.def.decorators = mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Temporalize).cloned().collect();
            final_calc.def.order_by = mp.proj.def.order_by;
            let final_calc = Rc::new(final_calc);
            let mut sources = vec![Reference::Node { entity: crate::dag::Entity::Proj(shifted_calc), node: shifted }];
            if t.bool("percent_change", false) {
                sources.push(Reference::Node { entity: crate::dag::Entity::Proj(re_calc), node: re_agg });
            } else {
                destroy_with_orphans(graph, re_agg);
            }
            graph.nodes[root].field_refs.insert(
                crate::dag::RefKey::Proj(final_calc.pid),
                Reference::Multi {
                    entity: crate::dag::Entity::Proj(final_calc.clone()),
                    expression: Some(MultiExpr::Calc(final_calc.clone())),
                    sources,
                },
            );
            graph.nodes[root].replace_projection(mp.proj.pid, final_calc);
            return Ok(());
        }
    }
    // `lod: exclude` or `lod: fixed` on a measure: the value comes from a
    // coarser sub-graph, which is cloned with its date filters moved back.
    if let Some(Reference::Node { entity: crate::dag::Entity::Proj(current), node: coarse }) =
        graph.nodes[root].field_refs.get(&crate::dag::RefKey::Proj(mp.proj.pid)).cloned()
    {
        return process_coarse_lod(graph, semantic, q, mp, &t, current, coarse);
    }
    let agg = graph.live().find(|n| n.purpose.is_none() && n.kind == NodeKind::Aggregation && n.has_proj(mp.proj.pid)).map(|n| n.id);
    let agg = agg.ok_or_else(|| Error::Resolution(format!("No aggregation node holds {}", mp.identity())))?;
    let calc = transformed_calculation(graph, semantic, q, field, &t, Some(agg), Some(mp))?;
    let sql = if t.bool("percent_change", false) {
        let current_ref = if mp.proj.is_filtered() { format!("[{}]", mp.alias) } else { format!("[{}]@m", field.name) };
        format!(
            "( ({}) - ([{}]) ) /\n\t\t({})",
            current_ref,
            calc.alias(),
            graph.dialect.null_if_zero(&format!("[{}]*1.00", calc.alias()))?
        )
    } else {
        format!("[{}]", calc.alias())
    };
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &sql)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Temporalize).cloned().collect();
    final_calc.def.order_by = mp.proj.def.order_by;
    let root = graph.root();
    graph.nodes[root].replace_projection(mp.proj.pid, Rc::new(final_calc));
    Ok(())
}

/// A measure under `lod: exclude` or `lod: fixed`, compared with its
/// earlier period: the coarse node is cloned with its date filters moved
/// back and any date it still projects pushed forward. An excluded date
/// is not projected there, so the earlier value is one figure for the
/// whole earlier period, and it moves as with no date projected.
fn process_coarse_lod<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    t: &Comparison<'a>,
    current: Rc<ResolvedProjection<'a>>,
    coarse: NodeId,
) -> Result<()> {
    if !graph.nodes[coarse].is_agg() {
        return Err(Error::Unimplemented("temporalize over an lod: exclude or lod: fixed measure read across facts"));
    }
    let field = mp.field().ok_or_else(|| Error::Resolution(format!("{} has no measure", mp.alias)))?;
    let prior_alias = digest(&format!("{}|lod_coarse", mp.alias), t);
    let shifted = shifted_lod_entity(graph, semantic, q, coarse, t)?;
    transform_date_projections(graph, shifted, t)?;
    let mut prior = ResolvedProjection::for_field(field);
    prior.def.alias = Some(prior_alias.clone());
    prior.def.ordinal = current.def.ordinal;
    let prior = Rc::new(prior);
    graph.nodes[shifted].replace_projection(current.pid, prior.clone());
    let root = graph.root();
    graph.add_edge(shifted, root);
    let percent = t.bool("percent_change", false);
    // The current value under an alias of its own: the output takes the
    // projection's alias.
    let current_alias = digest(&format!("{}|lod_coarse_current", mp.alias), t);
    let sql = if percent {
        format!(
            "( ([{}]) - ([{}]) ) /\n\t\t({})",
            current_alias,
            prior_alias,
            graph.dialect.null_if_zero(&format!("[{}]*1.00", prior_alias))?
        )
    } else {
        format!("[{}]", prior_alias)
    };
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &sql)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Temporalize).cloned().collect();
    final_calc.def.order_by = mp.proj.def.order_by;
    let final_calc = Rc::new(final_calc);
    let mut sources = vec![Reference::Node { entity: crate::dag::Entity::Proj(prior), node: shifted }];
    if percent {
        let mut renamed = ResolvedProjection::for_field(field);
        renamed.def.alias = Some(current_alias);
        renamed.def.ordinal = current.def.ordinal;
        let renamed = Rc::new(renamed);
        graph.nodes[coarse].replace_projection(current.pid, renamed.clone());
        sources.push(Reference::Node { entity: crate::dag::Entity::Proj(renamed), node: coarse });
    } else {
        destroy_with_orphans(graph, coarse);
    }
    graph.nodes[root].field_refs.insert(
        crate::dag::RefKey::Proj(final_calc.pid),
        Reference::Multi {
            entity: crate::dag::Entity::Proj(final_calc.clone()),
            expression: Some(MultiExpr::Calc(final_calc.clone())),
            sources,
        },
    );
    graph.nodes[root].replace_projection(mp.proj.pid, final_calc);
    Ok(())
}

/// Rails `process_calculation`: every measure the formula reads, directly or
/// through a projected measure's alias, is swapped for its comparison-period
/// static; the result replaces the calculation at the root.
fn process_calculation<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    merge: NodeId,
) -> Result<()> {
    let t = Comparison { t: temporalizer(mp), date: first_date(q).cloned() };
    let original = mp.proj.def.sql.clone().unwrap_or_default();
    let mut transformed = update_transformed_fields(graph, semantic, q, &mp.proj, &original, &t)?;
    for r in mp.proj.def.projection_refs.clone() {
        transformed = update_transformed_projection_refs(graph, semantic, q, &transformed, &r, merge, &t, &mp.proj)?;
    }
    if t.bool("percent_change", false) {
        transformed = format!("(({}) - ({})) / \n\t\t({})", original, transformed, graph.dialect.null_if_zero(&transformed)?);
    }
    let mut final_calc = (*q.static_calc(semantic, &mp.alias, &transformed)).clone_shallow();
    final_calc.set_source(Some(mp.proj.clone()));
    final_calc.def.decorators = mp.decorators().into_iter().filter(|d| d.kind != DecoratorKind::Temporalize).cloned().collect();
    final_calc.def.order_by = mp.proj.def.order_by;
    let root = graph.root();
    graph.nodes[root].replace_projection(mp.proj.pid, Rc::new(final_calc));
    Ok(())
}

fn update_transformed_fields<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    calc: &Rc<ResolvedProjection<'a>>,
    sql: &str,
    t: &Comparison<'a>,
) -> Result<String> {
    let mut out = sql.to_string();
    for m in calc.field_refs.iter().filter(|f| f.is_measure()) {
        let tf = transformed_calculation(graph, semantic, q, m, t, None, None)?;
        out = entity_gsub(&out, &m.name, &format!("[{}]", tf.alias()));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn update_transformed_projection_refs<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    sql: &str,
    alias: &str,
    merge: NodeId,
    t: &Comparison<'a>,
    parent: &Rc<ResolvedProjection<'a>>,
) -> Result<String> {
    let Some(pj) = graph.nodes[merge].projections.iter().find(|p| p.proj.match_alias(alias)).cloned() else { return Ok(sql.to_string()) };
    let mut out = sql.to_string();
    if !pj.is_calculation() && pj.is_measure() && pj.proj.pid != parent.pid {
        let pj_agg = if pj.proj.is_filtered() {
            graph.live().find(|n| n.purpose.is_none() && n.kind == NodeKind::Aggregation && n.has_proj(pj.proj.pid)).map(|n| n.id)
        } else {
            None
        };
        let tf = transformed_calculation(graph, semantic, q, pj.field().expect("field"), t, pj_agg, None)?;
        out = entity_gsub(&out, &pj.proj.alias(), &format!("[{}]", tf.alias()));
    } else if pj.is_calculation() && pj.proj.pid != parent.pid {
        // A referenced calculation is inlined with its own measures moved to
        // the comparison period, recursively, so the whole formula shifts as
        // one. (Rails stops here with an undefined method.)
        let inner = transformed_formula(graph, semantic, q, &pj.proj, merge, t, &mut vec![parent.pid, pj.proj.pid])?;
        out = entity_gsub(&out, &pj.proj.alias(), &format!("({inner})"));
    }
    Ok(out)
}

/// A calculation's formula with every measure it stands on, directly or
/// through aliases, replaced by the comparison-period static. `seen` guards
/// alias cycles.
fn transformed_formula<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    calc: &Rc<ResolvedProjection<'a>>,
    merge: NodeId,
    t: &Comparison<'a>,
    seen: &mut Vec<usize>,
) -> Result<String> {
    let original = calc.def.sql.clone().unwrap_or_default();
    let mut out = update_transformed_fields(graph, semantic, q, calc, &original, t)?;
    for r in calc.def.projection_refs.clone() {
        let Some(pj) = graph.nodes[merge].projections.iter().find(|p| p.proj.match_alias(&r)).cloned() else { continue };
        if !pj.is_calculation() && pj.is_measure() {
            let pj_agg = if pj.proj.is_filtered() {
                graph.live().find(|n| n.purpose.is_none() && n.kind == NodeKind::Aggregation && n.has_proj(pj.proj.pid)).map(|n| n.id)
            } else {
                None
            };
            let tf = transformed_calculation(graph, semantic, q, pj.field().expect("field"), t, pj_agg, None)?;
            out = entity_gsub(&out, &pj.proj.alias(), &format!("[{}]", tf.alias()));
        } else if pj.is_calculation() {
            if seen.contains(&pj.proj.pid) {
                return Err(Error::Resolution(format!("Calculation {} references itself through {}", calc.alias(), pj.proj.alias())));
            }
            seen.push(pj.proj.pid);
            let inner = transformed_formula(graph, semantic, q, &pj.proj, merge, t, seen)?;
            out = entity_gsub(&out, &pj.proj.alias(), &format!("({inner})"));
        }
    }
    Ok(out)
}

fn process_compound<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    mp: &Projected<'a>,
    merge: NodeId,
    exp: &'a zsql_semantic::Expression,
) -> Result<()> {
    let t = Comparison { t: temporalizer(mp), date: first_date(q).cloned() };
    let mut original = exp.sql.clone().unwrap_or_default();
    let refs: Vec<&Field> = exp.dimension_ref_ids.iter().chain(exp.measure_ref_ids.iter()).filter_map(|i| semantic.field(*i)).collect();
    for f in &refs {
        let ty = if f.is_dimension() { "@D" } else { "@M" };
        original = entity_gsub(&original, &f.name, &format!("[{}]{}", f.name, ty));
    }
    let mut transformed = original.clone();
    for m in refs.iter().filter(|f| f.is_measure()) {
        let calc = transformed_calculation(graph, semantic, q, m, &t, None, None)?;
        transformed = entity_gsub(&transformed, &m.name, &format!("[{}]", calc.alias()));
    }
    if t.bool("percent_change", false) {
        transformed = format!("(({}) - ({})) / \n\t\t({})", original, transformed, graph.dialect.null_if_zero(&transformed)?);
    }
    let calc = q.static_calc(semantic, &mp.alias, &transformed);
    let key = mp.proj.field_id().map(crate::dag::RefKey::Field).unwrap_or(crate::dag::RefKey::Proj(mp.proj.pid));
    if let Some(Reference::Multi { expression, .. }) = graph.nodes[merge].field_refs.get_mut(&key) {
        *expression = Some(MultiExpr::Calc(calc));
    }
    Ok(())
}

/// The comparison-period static for the measure, on the transformed node.
fn transformed_calculation<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    measure: &'a Field,
    t: &Comparison<'a>,
    agg: Option<NodeId>,
    mp: Option<&Projected<'a>>,
) -> Result<Rc<ResolvedProjection<'a>>> {
    let agg = match agg {
        Some(a) => a,
        None => graph
            .live()
            .find(|n| {
                n.purpose.is_none()
                    && n.kind == NodeKind::Aggregation
                    && n.has_field(measure.id)
                    && crate::visitors::segmentation::node_slice_signature(n).is_empty()
            })
            .or_else(|| graph.live().find(|n| n.purpose.is_none() && n.kind == NodeKind::Aggregation && n.has_field(measure.id)))
            .map(|n| n.id)
            .ok_or_else(|| Error::Resolution(format!("No aggregation node holds {}", measure.name)))?,
    };
    let slice_sig = crate::visitors::segmentation::node_slice_signature(&graph.nodes[agg]);
    let transformed = find_or_create_transformed_node(graph, semantic, q, measure, t, agg)?;
    let digest_key =
        if slice_sig.filter_key.is_empty() { measure.name.clone() } else { format!("{}|{}", measure.name, slice_sig.filter_key) };
    let alias = digest(&digest_key, t);
    let calc = match graph.nodes[transformed].projections.iter().find(|p| p.is_calculation() && p.proj.match_alias(&alias)) {
        Some(p) => p.proj.clone(),
        None => {
            let c = (*q.static_calc(semantic, &alias, &format!("[{}]@m", measure.name))).clone_shallow();
            c.set_source(
                graph.nodes[agg]
                    .projections
                    .iter()
                    .find(|p| p.field().map(|f| f.id == measure.id).unwrap_or(false))
                    .map(|p| p.proj.clone()),
            );
            let c = Rc::new(c);
            graph.nodes[transformed].add_projection(c.clone());
            c
        }
    };

    if !t.bool("percent_change", false) {
        // The displayed value is the comparison alone: this projection leaves
        // the current-period node.
        if let Some(mp) = mp {
            graph.nodes[agg].delete_projection(mp.proj.pid);
        }
        let plain_left =
            graph.nodes[agg].projections.iter().any(|p| !p.is_calculation() && p.field().map(|f| f.id == measure.id).unwrap_or(false));
        if !plain_left {
            let root = graph.root();
            let agg_fids: Vec<usize> = graph.nodes[agg].filters.iter().map(|f| f.fid()).collect();
            let doomed: Vec<usize> = graph.nodes[root]
                .filters
                .iter()
                .filter(|f| f.is_measure() && f.field().id == measure.id && agg_fids.contains(&f.fid()))
                .map(|f| f.fid())
                .collect();
            for fid in doomed {
                graph.nodes[root].delete_filter(fid);
            }
        }
        if !graph.nodes[agg].projections.iter().any(|p| p.is_measure() || p.is_calculation()) {
            let inputs = graph.nodes[agg].inputs.clone();
            graph.destroy_node(agg);
            // An input only this node read, the current period's snapshot
            // dates once the comparison has its own, goes with it: left
            // behind with no output, it would read as the graph's root.
            let mut orphans = inputs;
            while let Some(n) = orphans.pop() {
                if !graph.nodes[n].removed && graph.nodes[n].outputs.is_empty() {
                    orphans.extend(graph.nodes[n].inputs.clone());
                    graph.destroy_node(n);
                }
            }
        }
    }
    Ok(calc)
}

fn find_or_create_transformed_node<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    measure: &'a Field,
    t: &Comparison<'a>,
    agg: NodeId,
) -> Result<NodeId> {
    let transform = t.str("transform").unwrap_or("").to_string();
    let agg_dims: HashSet<String> = graph.nodes[agg].projections.iter().filter(|p| p.is_dimension()).map(grain_key).collect();
    let slice_sig = crate::visitors::segmentation::node_slice_signature(&graph.nodes[agg]);
    let found = graph
        .live()
        .find(|n| {
            n.purpose == Some("temporal")
                && n.id != agg
                && n.kind == NodeKind::Aggregation
                && n.universe.as_ref().map(|u| u.has_measure(measure.id)).unwrap_or(false)
                && n.projections.iter().filter(|p| p.is_dimension()).map(grain_key).collect::<HashSet<_>>() == agg_dims
                && crate::visitors::segmentation::node_slice_signature(n) == slice_sig
                && n.transform.as_deref() == Some(transform.as_str())
        })
        .map(|n| n.id);
    if let Some(n) = found {
        return Ok(n);
    }
    let projections: Vec<Rc<ResolvedProjection<'a>>> =
        graph.nodes[agg].projections.iter().filter(|p| p.is_dimension()).map(|p| p.proj.clone()).collect();
    let mut filters: Vec<Filtered<'a>> = graph.nodes[agg].filters.iter().filter(|f| !f.is_date()).cloned().collect();
    // Date filters will be shifted, so they get uncoupled copies.
    filters.extend(graph.nodes[agg].filters.iter().filter(|f| f.is_date()).map(|f| Filtered::new(f.filter.clone())));
    let agg_filter_tree = graph.nodes[agg].filter_tree.clone();
    let agg_extra_where = graph.nodes[agg].extra_where.clone();
    let base = graph.nodes[agg].universe.clone().expect("agg universe");
    let root = graph.root();
    let id = create_agg_node(graph, semantic, q, base, projections, vec![])?;
    graph.nodes[id].filters = filters;
    graph.nodes[id].filter_tree = agg_filter_tree;
    graph.nodes[id].extra_where = agg_extra_where;
    // Subtrees were set without the filters; rebuild with them.
    crate::resolver::set_subtrees(graph, id, semantic, q)?;
    // Copy pre-bound lod entity refs from `agg` onto `id`.
    copy_node_entity_refs(graph, agg, id);
    graph.add_edge(id, root);
    clone_inputs_and_strategies(graph, semantic, q, agg, id, t, false)?;
    graph.nodes[id].purpose = Some("temporal");
    graph.nodes[id].transform = Some(transform);
    transform_date_projections(graph, id, t)?;
    transform_date_filters(graph, id, t)?;
    Ok(id)
}

/// Destroys `nid` and recursively cleans up any input (plain or strategy, such
/// as a snapshot as-of node) that becomes orphaned with no remaining outputs.
fn destroy_with_orphans(graph: &mut Graph, nid: NodeId) {
    if graph.nodes[nid].removed {
        return;
    }
    let inputs = graph.nodes[nid].inputs.clone();
    graph.destroy_node(nid);
    for inp in inputs {
        if !graph.nodes[inp].removed && graph.nodes[inp].outputs.is_empty() {
            destroy_with_orphans(graph, inp);
        }
    }
}

/// Copies pre-bound `RefKey::Proj -> Reference::Node` entity-join references from `src` to `dst`.
fn copy_node_entity_refs<'a>(graph: &mut Graph<'a>, src: NodeId, dst: NodeId) {
    for (k, v) in graph.nodes[src].field_refs.clone() {
        if matches!(k, crate::dag::RefKey::Proj(_)) && matches!(v, Reference::Node { .. }) {
            graph.nodes[dst].field_refs.insert(k, v);
        }
    }
}

/// Mirrors `src`'s inputs and strategies onto a temporally shifted clone `dst`:
/// - snapshot strategies with date filters are shifted via `shifted_snapshot`;
/// - `LodEntityJoin` strategies with `query_filters: Apply` and date filters are
///   recursively shifted via `shifted_lod_entity`, rebinding `dst.field_refs`;
/// - all other strategies (including `top_n` `SegmentByJoinKeys` and date-less
///   snapshot/entity strategies) are reattached directly;
/// - plain inputs are either recursively shifted (`recurse_plain = true`, used
///   for `Merge` nodes inside LOD sub-graphs) or reattached as-is.
fn clone_inputs_and_strategies<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    src: NodeId,
    dst: NodeId,
    t: &Comparison<'a>,
    recurse_plain: bool,
) -> Result<()> {
    for input in graph.nodes[src].inputs.clone() {
        match graph.nodes[src].strategies.iter().find(|s| s.node == input).cloned() {
            // A snapshot measure's as-of dates come from a node filtered
            // like the measure. The comparison period needs its own,
            // filtered back as far as the measure is; sharing the current
            // one held the earlier period to dates it never reached, and
            // the first period compared with nothing.
            Some(s) if graph.nodes[s.node].purpose == Some("snapshot") && graph.nodes[s.node].filters.iter().any(|f| f.is_date()) => {
                let snap = shifted_snapshot(graph, semantic, q, s.node, t)?;
                graph.add_strategy_edge(crate::dag::Strategy { node: snap, kind: s.kind.clone() }, dst);
            }
            Some(s)
                if matches!(s.kind, crate::dag::StrategyKind::LodEntityJoin { query_filters: zsql_spec::LodQueryFilters::Apply, .. })
                    && subtree_has_date_filters(graph, s.node) =>
            {
                let shifted_cte = shifted_lod_entity(graph, semantic, q, s.node, t)?;
                graph.add_strategy_edge(crate::dag::Strategy { node: shifted_cte, kind: s.kind.clone() }, dst);
                // Rebind any RefKey::Proj on `dst` pointing to `s.node` so it reads from `shifted_cte`.
                for r in graph.nodes[dst].field_refs.values_mut() {
                    if let Reference::Node { node, .. } = r {
                        if *node == s.node {
                            *node = shifted_cte;
                        }
                    }
                }
            }
            Some(s) => graph.add_strategy_edge(s, dst),
            None => {
                if recurse_plain {
                    let child = shifted_lod_entity(graph, semantic, q, input, t)?;
                    graph.add_edge(child, dst);
                } else {
                    graph.add_edge(input, dst);
                }
            }
        }
    }
    Ok(())
}

/// A copy of a snapshot node with its date filters moved back one period
/// of the comparison. Its projections stay as they are: it answers which
/// date each period's snapshot was taken on, and the rows join on that
/// date itself.
fn shifted_snapshot<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    snap: NodeId,
    t: &Comparison<'a>,
) -> Result<NodeId> {
    let projections: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[snap].projections.iter().map(|p| p.proj.clone()).collect();
    let mut filters: Vec<Filtered<'a>> = graph.nodes[snap].filters.iter().filter(|f| !f.is_date()).cloned().collect();
    filters.extend(graph.nodes[snap].filters.iter().filter(|f| f.is_date()).map(|f| Filtered::new(f.filter.clone())));
    let snap_filter_tree = graph.nodes[snap].filter_tree.clone();
    let snap_extra_where = graph.nodes[snap].extra_where.clone();
    let base = graph.nodes[snap].universe.clone().expect("snapshot universe");
    let id = create_agg_node(graph, semantic, q, base, projections, vec![])?;
    graph.nodes[id].filters = filters;
    graph.nodes[id].filter_tree = snap_filter_tree;
    graph.nodes[id].extra_where = snap_extra_where;
    crate::resolver::set_subtrees(graph, id, semantic, q)?;
    graph.nodes[id].purpose = Some("snapshot");
    transform_date_filters(graph, id, t)?;
    Ok(id)
}

fn subtree_has_date_filters(graph: &Graph, nid: NodeId) -> bool {
    if graph.nodes[nid].filters.iter().any(|f| f.is_date()) {
        return true;
    }
    graph.nodes[nid].inputs.iter().any(|&c| subtree_has_date_filters(graph, c))
}

/// Clones a `lod: fixed` entity CTE or `lod: include` inner graph (which may be a
/// single `Aggregation` or a cross-fact `Merge` over child `Aggregation`s) with its
/// date filters and snapshot/entity/top_n strategies shifted or reattached for the
/// comparison period.
fn shifted_lod_entity<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    nid: NodeId,
    t: &Comparison<'a>,
) -> Result<NodeId> {
    if graph.nodes[nid].is_merge() {
        let projs: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[nid].projections.iter().map(|p| p.proj.clone()).collect();
        let filters: Vec<Rc<crate::resolved::ResolvedFilter<'a>>> = graph.nodes[nid].filters.iter().map(|f| f.filter.clone()).collect();
        let join_type = graph.nodes[nid].join_type.clone();
        let should_gb = graph.nodes[nid].should_group_by;
        let merge = crate::dag::Node::merge(projs, filters, join_type);
        let new_id = graph.add_node(merge);
        graph.nodes[new_id].should_group_by = should_gb;
        graph.nodes[new_id].purpose = graph.nodes[nid].purpose;
        graph.nodes[new_id].transform = t.str("transform").map(str::to_string);
        copy_node_entity_refs(graph, nid, new_id);
        clone_inputs_and_strategies(graph, semantic, q, nid, new_id, t, true)?;
        return Ok(new_id);
    }
    let projections: Vec<Rc<ResolvedProjection<'a>>> = graph.nodes[nid].projections.iter().map(|p| p.proj.clone()).collect();
    let mut filters: Vec<Filtered<'a>> = graph.nodes[nid].filters.iter().filter(|f| !f.is_date()).cloned().collect();
    filters.extend(graph.nodes[nid].filters.iter().filter(|f| f.is_date()).map(|f| Filtered::new(f.filter.clone())));
    let ft = graph.nodes[nid].filter_tree.clone();
    let ew = graph.nodes[nid].extra_where.clone();
    let purpose = graph.nodes[nid].purpose;
    let base = graph.nodes[nid].universe.clone().expect("lod entity universe");
    let id = create_agg_node(graph, semantic, q, base, projections, vec![])?;
    graph.nodes[id].filters = filters;
    graph.nodes[id].filter_tree = ft;
    graph.nodes[id].extra_where = ew;
    crate::resolver::set_subtrees(graph, id, semantic, q)?;
    copy_node_entity_refs(graph, nid, id);
    clone_inputs_and_strategies(graph, semantic, q, nid, id, t, false)?;
    graph.nodes[id].purpose = purpose.or(Some("lod_shifted"));
    graph.nodes[id].transform = t.str("transform").map(str::to_string);
    transform_date_filters(graph, id, t)?;
    Ok(id)
}

/// Clones a `lod: include` `re_agg` Merge + its inner sub-graph with date filters
/// shifted back one period and projected dates pushed forward one period.
fn shifted_lod_include<'a>(
    graph: &mut Graph<'a>,
    semantic: &'a SemanticModel,
    q: &ResolvedQuery<'a>,
    re_agg: NodeId,
    t: &Comparison<'a>,
    prior_alias: &str,
) -> Result<(NodeId, Rc<ResolvedProjection<'a>>)> {
    let orig_inner =
        graph.nodes[re_agg].plain_inputs().first().copied().ok_or_else(|| Error::Resolution("lod_include has no inner node".into()))?;
    let shifted_inner = shifted_lod_entity(graph, semantic, q, orig_inner, t)?;
    // Push projected date dimensions forward on the shifted inner leaf agg nodes.
    fn push_dates<'a>(graph: &mut Graph<'a>, nid: NodeId, t: &Comparison<'a>) -> Result<()> {
        if graph.nodes[nid].is_merge() {
            for c in graph.nodes[nid].plain_inputs() {
                push_dates(graph, c, t)?;
            }
        } else {
            transform_date_projections(graph, nid, t)?;
        }
        Ok(())
    }
    push_dates(graph, shifted_inner, t)?;

    let orig_calc = graph.nodes[re_agg]
        .projections
        .iter()
        .find(|p| p.is_calculation())
        .map(|p| p.proj.clone())
        .ok_or_else(|| Error::Resolution("lod_include has no calculation".into()))?;
    let new_calc_raw = ResolvedProjection::for_calc_typed(
        orig_calc.def.sql.clone().unwrap_or_default(),
        prior_alias.to_string(),
        orig_calc.def.ordinal,
        orig_calc.field_refs.iter().copied().filter(|f| f.is_measure()).collect(),
        orig_calc.field_refs.iter().copied().filter(|f| f.is_dimension()).collect(),
        orig_calc.def.calc_kind,
        false,
    );
    let new_calc = Rc::new(new_calc_raw);

    let mut projs: Vec<Rc<ResolvedProjection<'a>>> =
        graph.nodes[re_agg].projections.iter().filter(|p| p.is_dimension()).map(|p| p.proj.clone()).collect();
    projs.push(new_calc.clone());

    let join_type = graph.nodes[re_agg].join_type.clone();
    let should_gb = graph.nodes[re_agg].should_group_by;
    let mut merge = crate::dag::Node::merge(projs, vec![], join_type);
    merge.should_group_by = should_gb;
    merge.purpose = Some("temporal");
    merge.transform = t.str("transform").map(str::to_string);
    let shifted_re_agg = graph.add_node(merge);
    graph.add_edge(shifted_inner, shifted_re_agg);

    if let Some(Reference::Multi { sources, .. }) = graph.nodes[re_agg].field_refs.get(&crate::dag::RefKey::Proj(orig_calc.pid)).cloned() {
        let rebound: Vec<Reference<'a>> = sources
            .into_iter()
            .map(|r| match r {
                Reference::Node { entity, .. } => Reference::Node { entity, node: shifted_inner },
                other => other,
            })
            .collect();
        graph.nodes[shifted_re_agg].field_refs.insert(
            crate::dag::RefKey::Proj(new_calc.pid),
            Reference::Multi {
                entity: crate::dag::Entity::Proj(new_calc.clone()),
                expression: Some(MultiExpr::Calc(new_calc.clone())),
                sources: rebound,
            },
        );
    }
    Ok((shifted_re_agg, new_calc))
}

/// Push projected dates forward one period so the comparison rows join.
fn transform_date_projections<'a>(graph: &mut Graph<'a>, id: NodeId, t: &Comparison<'a>) -> Result<()> {
    let u = unit(t);
    // Forward by what the filters moved back: whole weeks at a fine grain.
    let date = t.date.as_deref();
    let shift = if is_previous(t) { previous_moves(graph, id, date).1 } else { shift_of(&u, date) };
    let base_sql = match shift {
        Shift::Days(n) if is_previous(t) || matches!(u.as_str(), "month" | "quarter" | "year") => {
            graph.dialect.date_add("day", n, "@expression")?
        }
        Shift::Months(n) if is_previous(t) => graph.dialect.date_add("month", n as i64, "@expression")?,
        Shift::Seconds(n) if n % 3600 == 0 => graph.dialect.date_add("hour", n / 3600, "@expression")?,
        Shift::Seconds(n) => graph.dialect.date_add("second", n, "@expression")?,
        _ => graph.dialect.date_add(&u, 1, "@expression")?,
    };
    // Whole years, for a date extracted to its year.
    let years = match (is_previous(t), shift) {
        (false, _) if u == "year" => Some(1),
        (true, Shift::Months(n)) if n % 12 == 0 => Some(n as i64 / 12),
        _ => None,
    };
    let grain = projected_grain(date);
    for p in graph.nodes[id].projections.iter_mut().filter(|p| p.field().map(|f| f.is_date()).unwrap_or(false)) {
        let extract =
            p.proj.def.decorators.iter().find(|d| d.kind == DecoratorKind::Extract).and_then(|d| d.str("extract").map(str::to_string));
        let sql = match extract.as_deref() {
            Some("year") if !is_previous(t) => Some("@expression + 1".to_string()),
            Some("year") => years.map(|y| format!("@expression + {y}")),
            Some("year_month") => years.map(|y| format!("@expression + {}", 100 * y)),
            Some(_) => None,
            None if grain.as_deref() == Some("week") => Some(graph.dialect.truncate_date("week", &base_sql)?),
            None => Some(base_sql.clone()),
        };
        if let Some(sql) = sql {
            // Rails normalizes the customizer's template to lowercase.
            let mut attrs = zsql_spec::Attrs::new();
            attrs.insert("custom_sql".into(), serde_json::Value::String(sql.trim().to_lowercase()));
            p.local_decorators.push(Decorator::custom(DecoratorKind::Customize, attrs));
        }
    }
    Ok(())
}

/// Move the date filters back one period, each keeping its predicate:
/// the comparison rows are those the same filter keeps a period earlier.
/// Each value is resolved to its period and the period moves
/// (`docs/time-resolution.md` 7.1); nothing snaps to the projected grain,
/// so a range the query cuts short stays cut short (7.2).
fn transform_date_filters<'a>(graph: &mut Graph<'a>, id: NodeId, t: &Comparison<'a>) -> Result<()> {
    let date = t.date.as_deref();
    if is_previous(t) {
        let (moves, _) = previous_moves(graph, id, date);
        for f in graph.nodes[id].filters.iter_mut() {
            if let Some(s) = moves.get(&f.fid()) {
                f.shift = Some(*s);
            }
        }
        return Ok(());
    }
    let shift = shift_of(&unit(t), date);
    for f in graph.nodes[id].filters.iter_mut().filter(|f| f.is_date()) {
        // A date compared with another field moves with the rows.
        if !f.filter.others.is_empty() {
            continue;
        }
        match f.predicate {
            Predicate::Between
            | Predicate::GreaterThan
            | Predicate::GreaterThanOrEqualTo
            | Predicate::LessThan
            | Predicate::LessThanOrEqualTo
            | Predicate::Equals
            | Predicate::DoesNotEqual
            | Predicate::InList
            | Predicate::ExcludeList => f.shift = Some(shift),
            Predicate::IsNull | Predicate::IsNotNull => {}
            other => {
                return Err(Error::Resolution(format!(
                    "a period comparison cannot move the date filter on {} that uses {}; filter it with a range",
                    f.field().name,
                    other.name()
                )))
            }
        }
    }
    Ok(())
}

/// One period of the comparison's unit. A year compared at week or day
/// grain is 364 days, so each week or day meets the same weekday a year
/// earlier, as retail calendars count (7.4).
///
/// At a fine grain (`retail_grain`) a month, quarter and year move whole
/// weeks: 28, 91 and 364 days, so each week or day meets the same weekday
/// (`docs/previous-period.md` section 1).
fn shift_of(u: &str, date: Option<&ResolvedProjection>) -> Shift {
    let fine = retail_grain(date);
    match u {
        "day" => Shift::Days(1),
        "week" => Shift::Days(7),
        "month" if fine => Shift::Days(28),
        "month" => Shift::Months(1),
        "quarter" if fine => Shift::Days(91),
        "quarter" => Shift::Months(3),
        "year" if fine => Shift::Days(364),
        _ => Shift::Months(12),
    }
}

/// The comparison date: the query's first projected date. Every period
/// comparison reads its grain and pushes it forward; other projected
/// dates are not consulted.
fn first_date<'q, 'a>(q: &'q ResolvedQuery<'a>) -> Option<&'q Rc<ResolvedProjection<'a>>> {
    q.projections.iter().find(|p| p.field.map(|f| f.is_date()).unwrap_or(false))
}

/// The comparison date's grain: its truncation, or for a bare date the
/// field's finest declared grain (a day when it declares none). None
/// when there is no comparison date or it is extracted to a part.
fn comparison_grain(date: Option<&ResolvedProjection>) -> Option<Grain> {
    let date = date?;
    let decorators = &date.def.decorators;
    if decorators.iter().any(|d| d.kind == DecoratorKind::Extract) {
        return None;
    }
    match decorators.iter().find(|d| d.kind == DecoratorKind::Truncate).and_then(|d| d.grain()) {
        Some(g) => Grain::from_name(g),
        None => Some(date.field.and_then(dates::field_grain).unwrap_or(Grain::Day)),
    }
}

/// Whether the comparison date is at hour, day or week grain.
fn retail_grain(date: Option<&ResolvedProjection>) -> bool {
    matches!(comparison_grain(date), Some(Grain::Hour | Grain::Day | Grain::Week))
}

/// `previous_period` on one node: how far each of its date filters moves
/// back, by filter id, and how far the comparison date moves forward
/// (`docs/previous-period.md` section 2). What it cannot move as written
/// it says in a warning.
fn previous_moves(graph: &mut Graph, id: NodeId, date: Option<&ResolvedProjection>) -> (HashMap<usize, Shift>, Shift) {
    let grain = comparison_grain(date);
    let fine = retail_grain(date);
    let projected = date.and_then(|p| p.field).map(|f| f.id);
    let dialect = graph.dialect.clone();
    let mut warnings = Vec::new();
    // Per field: each filter's move and the range's length.
    let mut by_field: Vec<(&Field, Vec<(usize, dates::PeriodMove)>)> = Vec::new();
    for f in graph.nodes[id].filters.iter().filter(|f| f.is_date() && f.filter.others.is_empty()) {
        if matches!(f.predicate, Predicate::IsNull | Predicate::IsNotNull) {
            continue;
        }
        let value = f.filter_value.as_deref().unwrap_or("");
        let m = dates::previous_period_move(&dialect, f.field(), f.predicate, value, f.filter_value_end.as_deref()).ok().flatten();
        let Some(m) = m else {
            warnings.push(
                Warning::new(
                    "comparison_filter_not_moved",
                    format!(
                        "previous_period cannot move the filter on {} that uses {}: it has no length, so it applies to both periods. Use between.",
                        f.field().name,
                        f.predicate.name()
                    ),
                )
                .field(f.field().uid.clone()),
            );
            continue;
        };
        match by_field.iter_mut().find(|(fld, _)| fld.id == f.field().id) {
            Some((_, v)) => v.push((f.fid(), m)),
            None => by_field.push((f.field(), vec![(f.fid(), m)])),
        }
    }
    let mut moves = HashMap::new();
    let mut forward = None;
    for (field, ms) in by_field {
        // Ranges on one field that would move apart move by the longer.
        let longest = *ms.iter().map(|(_, m)| m).max_by_key(|m| m.shift.approx_seconds()).expect("one move");
        if ms.iter().any(|(_, m)| m.shift != longest.shift) {
            warnings.push(
                Warning::new(
                    "comparison_filters_merged",
                    format!("previous_period moves the filters on {} by the longest of their lengths, so both move together.", field.name),
                )
                .field(field.uid.clone()),
            );
        }
        // A single month, quarter or year moves as its transform does.
        let shift = match longest.shift {
            Shift::Months(1) if fine => Shift::Days(28),
            Shift::Months(3) if fine => Shift::Days(91),
            Shift::Months(12) if fine => Shift::Days(364),
            s => s,
        };
        let shift = match (Some(field.id) == projected, grain) {
            (true, Some(g)) => {
                let (aligned, code) = align(shift, longest.length, g);
                if let Some(code) = code {
                    warnings.push(
                        Warning::new(
                            code,
                            format!(
                                "previous_period cannot move the filter on {} by its own length and keep {} buckets in line; it moves {} instead.",
                                field.name,
                                grain_name(g),
                                describe(aligned)
                            ),
                        )
                        .field(field.uid.clone()),
                    );
                }
                forward = Some(aligned);
                aligned
            }
            _ => shift,
        };
        for (fid, _) in ms {
            moves.insert(fid, shift);
        }
    }
    for w in warnings {
        graph.warn(w);
    }
    // With no filter on the comparison date, one of its buckets.
    let forward = forward.unwrap_or(match grain {
        Some(Grain::Hour) => Shift::Seconds(3600),
        Some(Grain::Week) => Shift::Days(7),
        Some(Grain::Month) => Shift::Months(1),
        Some(Grain::Quarter) => Shift::Months(3),
        Some(Grain::Year) => Shift::Months(12),
        _ => Shift::Days(1),
    });
    (moves, forward)
}

/// A move that keeps the comparison date's buckets in line, and the
/// warning code when it had to change.
fn align(shift: Shift, length: chrono::Duration, grain: Grain) -> (Shift, Option<&'static str>) {
    let days = (length.num_seconds() + 86_399) / 86_400;
    let round = |n: i64, unit: i64| n.div_euclid(unit) * unit + if n.rem_euclid(unit) == 0 { 0 } else { unit };
    let by_days = |unit: i64| (Shift::Days(round(days.max(1), unit)), Some("comparison_moved_by_days"));
    let by_months =
        |unit: i32, per: i64| (Shift::Months(unit * round(days.max(1), per) as i32 / per as i32), Some("comparison_moved_by_months"));
    match (grain, shift) {
        (Grain::Hour, Shift::Seconds(n)) if n % 3600 == 0 => (shift, None),
        (Grain::Hour, Shift::Seconds(n)) => (Shift::Seconds(round(n, 3600)), Some("comparison_moved_by_days")),
        (Grain::Hour | Grain::Day, Shift::Days(_)) => (shift, None),
        (Grain::Hour | Grain::Day, _) => by_days(1),
        (Grain::Week, Shift::Days(n)) if n % 7 == 0 => (shift, None),
        (Grain::Week, _) => by_days(7),
        (Grain::Month, Shift::Months(_)) => (shift, None),
        (Grain::Month, _) => by_months(1, 31),
        (Grain::Quarter, Shift::Months(n)) if n % 3 == 0 => (shift, None),
        (Grain::Quarter, Shift::Months(n)) => (Shift::Months(round(n as i64, 3) as i32), Some("comparison_moved_by_months")),
        (Grain::Quarter, _) => by_months(3, 92),
        (Grain::Year, Shift::Months(n)) if n % 12 == 0 => (shift, None),
        (Grain::Year, Shift::Months(n)) => (Shift::Months(round(n as i64, 12) as i32), Some("comparison_moved_by_months")),
        (Grain::Year, _) => by_months(12, 366),
    }
}

fn grain_name(g: Grain) -> &'static str {
    match g {
        Grain::Hour => "hour",
        Grain::Day => "day",
        Grain::Week => "week",
        Grain::Month => "month",
        Grain::Quarter => "quarter",
        Grain::Year => "year",
    }
}

fn describe(s: Shift) -> String {
    let (n, unit) = match s {
        Shift::Days(n) => (n, "day"),
        Shift::Months(n) => (n as i64, "month"),
        Shift::Seconds(n) if n % 3600 == 0 => (n / 3600, "hour"),
        Shift::Seconds(n) => (n, "second"),
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// How far one comparison moves one date filter back: what the datasource
/// chosen for the query has to hold besides the filter's own span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlierSpan {
    /// The comparison projection's alias.
    pub projection: String,
    /// The filter moved, by id.
    pub fid: usize,
    pub shift: Shift,
}

/// The moves the query's comparisons will make to `filters`, read before
/// any table is chosen, so partitions can be scored on both periods. The
/// comparison date is the query's first projected date, as the visitor
/// takes it; an lod that leaves the date out is not consulted here.
pub fn earlier_spans<'a>(
    q: &ResolvedQuery<'a>,
    dialect: &zsql_dialect::Dialect,
    filters: &[Rc<crate::resolved::ResolvedFilter<'a>>],
) -> Vec<EarlierSpan> {
    let date = first_date(q).map(|p| p.as_ref());
    let fine = retail_grain(date);
    let mut out = Vec::new();
    for p in &q.projections {
        let Some(t) = p.def.decorators.iter().find(|d| d.kind == DecoratorKind::Temporalize) else { continue };
        for f in filters.iter().filter(|f| f.is_date()) {
            let shift = if is_previous(t) {
                let value = f.def.filter_value.as_deref().unwrap_or("");
                let Ok(Some(m)) = dates::previous_period_move(dialect, f.field, f.def.predicate, value, f.def.filter_value_end.as_deref())
                else {
                    continue;
                };
                match m.shift {
                    Shift::Months(1) if fine => Shift::Days(28),
                    Shift::Months(3) if fine => Shift::Days(91),
                    Shift::Months(12) if fine => Shift::Days(364),
                    s => s,
                }
            } else if matches!(f.def.predicate, Predicate::IsNull | Predicate::IsNotNull) {
                continue;
            } else {
                shift_of(&unit(t), date)
            };
            let span = EarlierSpan { projection: p.alias(), fid: f.fid, shift };
            if !out.contains(&span) {
                out.push(span);
            }
        }
    }
    out
}

/// Whether the query compares any measure with an earlier period.
pub fn has_comparison(q: &ResolvedQuery) -> bool {
    q.projections.iter().any(|p| p.def.decorators.iter().any(|d| d.kind == DecoratorKind::Temporalize))
}
