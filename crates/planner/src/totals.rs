//! Total levels (docs/totals.md): the detail query with some dimensions
//! dropped, made from the lowered detail before either is planned.
//!
//! 1. Pin what the detail resolved: a window's or share's automatic
//!    partition and order, and the filters a share ignores, become
//!    explicit, so they mean at every level what they meant in the detail.
//! 2. Drop the filters that involve a measure: they are tested at a
//!    node's own grain, which a level changes.
//! 3. Drop the dimensions the level does not keep, and with them every
//!    projection that cannot be computed without them.

use crate::{Error, Result};
use serde_json::{json, Map, Value};
use zsql_semantic::{Field, FieldKind, SemanticModel};
use zsql_spec::{CalcKind, DecoratorKind, Filter, Level, LinkTarget, Projection, ProjectionKind, Query, Tree};

/// A level made into a query of its own.
#[derive(Debug, Clone)]
pub struct LevelQuery {
    pub query: Query,
    /// The column names of the detail's projections the level leaves out
    /// because they cannot be computed without a dropped dimension.
    pub absent: Vec<String>,
    /// The filters the level does not apply, in their spec shape.
    pub dropped_filters: Vec<Value>,
}

/// The decorator attribute a share's pinned ignorable filters travel in:
/// the uids of the dimensions whose filters its denominator ignores.
pub const IGNORE_FILTER_REFS: &str = "ignore_filter_refs";

pub fn level_query(semantic: &SemanticModel, aggregates: &[String], detail: &Query, level: &Level) -> Result<LevelQuery> {
    let field = |p: &Projection| p.field_uid.as_deref().and_then(|u| semantic.field_by_uid(u, p.field_kind));
    let column = |p: &Projection| zsql_spec::spec::derived_alias(p, field(p).map(|f| f.name.as_str()));
    let is_date = |p: &Projection| p.kind == ProjectionKind::Field && field(p).map(Field::is_date).unwrap_or(false);
    let field_dims: Vec<&Projection> = detail
        .projections
        .iter()
        .filter(|p| p.kind == ProjectionKind::Field && p.field_kind == Some(FieldKind::Dimension) && !p.is_static)
        .collect();

    let mut query = detail.clone();
    query.totals = vec![];
    query.limit = None;
    query.corrections = vec![];

    // 1. Pin.
    for p in query.projections.iter_mut() {
        let owner = column_of(semantic, p);
        for d in p.decorators.iter_mut() {
            match d.kind {
                DecoratorKind::Window => {
                    if d.strs("partition_refs").iter().any(|r| r == "-1") {
                        // As the window renders it: the row-axis dimensions that are not dates.
                        let uids: Vec<Value> = field_dims
                            .iter()
                            .filter(|x| x.axis == "row" && !is_date(x))
                            .filter_map(|x| x.field_uid.clone().map(Value::String))
                            .collect();
                        d.attrs.insert("partition_refs".into(), Value::Array(uids));
                    }
                    let order = d.map("order_by");
                    if let Some((_, dir)) = order.iter().find(|(k, _)| k == "-1") {
                        // The date on the x axis, else the first date.
                        let dates: Vec<&&Projection> = field_dims.iter().filter(|x| is_date(x)).collect();
                        let mut pinned = Map::new();
                        if let Some(uid) = dates.iter().find(|x| x.axis == "x").or(dates.first()).and_then(|x| x.field_uid.clone()) {
                            pinned.insert(uid, Value::String(dir.clone()));
                        }
                        d.attrs.insert("order_by".into(), Value::Object(pinned));
                    }
                }
                DecoratorKind::Contribute => {
                    let refs = d.strs("partition_refs");
                    let auto = d.is_null("partition_refs") || refs.iter().any(|r| r == "-1");
                    let denominator: Vec<String> = if auto {
                        // As `contribution::denominator_dimensions` derives it.
                        let date = field_dims.iter().find(|x| is_date(x));
                        let rest: Vec<&&Projection> =
                            field_dims.iter().filter(|x| date.map(|d| d.reference != x.reference).unwrap_or(true)).collect();
                        let chosen: Vec<&Projection> = match (date, rest.len()) {
                            (Some(d), n) if n > 0 => vec![*d],
                            (None, n) if n > 1 => vec![*rest[0]],
                            _ => vec![],
                        };
                        chosen.iter().filter_map(|x| x.field_uid.clone()).collect()
                    } else {
                        refs
                    };
                    if d.bool("ignore_partition_filters", true) && d.is_null(IGNORE_FILTER_REFS) {
                        let ignorable: Vec<Value> = field_dims
                            .iter()
                            .filter_map(|x| x.field_uid.clone())
                            .filter(|u| !denominator.contains(u))
                            .map(Value::String)
                            .collect();
                        d.attrs.insert(IGNORE_FILTER_REFS.into(), Value::Array(ignorable));
                    }
                    d.attrs.insert("partition_refs".into(), json!(denominator));
                }
                _ => continue,
            }
            // References match by field uid, so a field projected twice
            // cannot be told apart at a level.
            let mut read: Vec<String> = d.strs("partition_refs");
            read.extend(d.map("order_by").into_iter().map(|(k, _)| k));
            for uid in read {
                if field_dims.iter().filter(|x| x.field_uid.as_deref() == Some(uid.as_str())).count() > 1 {
                    let name = semantic.field_by_uid(&uid, Some(FieldKind::Dimension)).map(|f| f.name.clone()).unwrap_or(uid);
                    return Err(Error::Resolution(format!(
                        "totals: {owner} partitions or orders by {name}, which the query projects more than once, so a total level cannot tell which one it means"
                    )));
                }
            }
        }
    }

    // 2. Drop filters that run post-aggregation or post-window (Stage 2 / Stage 3,
    //    including semantic measure filters and PostAgg / temporalize / contribute /
    //    window alias filters), plus Stage-1 alias filters targeting a dropped dim.
    //    Global and partitioned `top_n` filters are Stage 1 and survive all total levels!
    let names: Vec<&str> = aggregates.iter().map(String::as_str).collect();
    let is_dropped_at_level = |f: &Filter| -> bool {
        if f.predicate == zsql_semantic::Predicate::TopN {
            return false;
        }
        let st = zsql_spec::filter_stage(f, &query.projections, &names);
        if st > zsql_spec::FilterStage::PreAgg {
            return true;
        }
        if let Some(pref) = &f.target_projection {
            if level.drop.contains(pref) {
                return true;
            }
        }
        for op in [&f.value_field, &f.value_end_field].into_iter().flatten() {
            if let Some(pref) = &op.target_projection {
                if level.drop.contains(pref) {
                    return true;
                }
            }
        }
        f.field_kind == Some(FieldKind::Measure)
            || [&f.value_field, &f.value_end_field].iter().any(|o| o.as_ref().map(|o| o.field_kind == FieldKind::Measure).unwrap_or(false))
    };
    let mut dropped_refs: Vec<String> = query.filters.iter().filter(|f| is_dropped_at_level(f)).map(|f| f.reference.clone()).collect();
    if let Some(tree) = query.filter_tree.take() {
        query.filter_tree = match prune(tree, &|r| dropped_refs.iter().any(|d| d == r)) {
            Pruned::Keep(t) => Some(t),
            Pruned::Drop(refs) => {
                dropped_refs.extend(refs);
                None
            }
        };
        // An `or` that held a dropped filter drops whole: its other leaves go too.
        if let Some(t) = &query.filter_tree {
            let mut kept = Vec::new();
            leaves(t, &mut kept);
            dropped_refs.extend(query.filters.iter().filter(|f| !kept.contains(&f.reference)).map(|f| f.reference.clone()));
        } else {
            dropped_refs.extend(query.filters.iter().map(|f| f.reference.clone()));
        }
    }
    dropped_refs.sort();
    dropped_refs.dedup();
    let dropped_filters: Vec<Value> = query
        .filters
        .iter()
        .filter(|f| dropped_refs.contains(&f.reference))
        .map(|f| filter_value(semantic, &detail.projections, f))
        .collect();
    query.filters.retain(|f| !dropped_refs.contains(&f.reference));

    // 3. Drop the dimensions the level does not keep, then what needs them.
    let dropped: Vec<&Projection> = detail.projections.iter().filter(|p| level.drop.contains(&p.reference)).collect();
    let mut removed: Vec<String> = level.drop.clone();
    let kept_uids: Vec<&str> =
        detail.projections.iter().filter(|p| level.keep.contains(&p.reference)).filter_map(|p| p.field_uid.as_deref()).collect();
    let dropped_uids: Vec<&str> = dropped.iter().filter_map(|p| p.field_uid.as_deref()).filter(|u| !kept_uids.contains(u)).collect();
    let has_date_filter =
        query.filters.iter().any(|f| semantic.field_by_uid(&f.field_uid, f.field_kind).map(Field::is_date).unwrap_or(false));
    let keeps_date = field_dims.iter().any(|x| is_date(x) && level.keep.contains(&x.reference));

    // Simplify `lod: exclude` when excluded dimensions are already dropped by
    // this level (§7: exclude simplifies at coarser levels, preserving
    // `query_filters: ignore | ignore_excluded` semantics).
    let kept_lod_dims: Vec<zsql_spec::LodDim> = detail
        .projections
        .iter()
        .filter(|p| level.keep.contains(&p.reference) && !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension))
        .filter_map(|p| {
            let uid = p.field_uid.clone()?;
            Some(zsql_spec::LodDim { field_uid: uid, decorators: p.decorators.clone() })
        })
        .collect();
    let filtered_dim_uids: Vec<&str> = query
        .filters
        .iter()
        .filter(|f| f.field_kind == Some(FieldKind::Dimension))
        .map(|f| f.field_uid.as_str())
        .collect();
    for p in query.projections.iter_mut() {
        if let Some(lod) = &mut p.lod {
            if let zsql_spec::LodKind::Exclude(dims) = &mut lod.kind {
                let qf = lod.query_filters;
                dims.retain(|d| {
                    !dropped_uids.contains(&d.field_uid.as_str())
                        || (qf == zsql_spec::LodQueryFilters::IgnoreExcluded && filtered_dim_uids.contains(&d.field_uid.as_str()))
                });
                if dims.is_empty() {
                    if qf == zsql_spec::LodQueryFilters::Apply {
                        p.lod = None;
                    } else {
                        lod.kind = zsql_spec::LodKind::Fixed(kept_lod_dims.clone());
                    }
                }
            }
        }
    }

    let mut absent: Vec<String> = Vec::new();
    loop {
        let removed_names: Vec<String> =
            detail.projections.iter().filter(|p| removed.contains(&p.reference)).map(|p| column(p).trim().to_lowercase()).collect();
        let newly: Vec<&Projection> = query
            .projections
            .iter()
            .filter(|p| !removed.contains(&p.reference))
            .filter(|p| {
                let reads_dropped = |uids: Vec<String>| uids.iter().any(|u| dropped_uids.contains(&u.as_str()));
                let decorated = p.decorators.iter().any(|d| match d.kind {
                    DecoratorKind::Window => {
                        let mut uids = d.strs("partition_refs");
                        uids.extend(d.map("order_by").into_iter().map(|(k, _)| k));
                        if let Some(Value::Array(items)) = d.attrs.get("order_by") {
                            for item in items {
                                if let Some(f) = item.get("field").and_then(Value::as_str) {
                                    uids.push(f.to_string());
                                }
                            }
                        }
                        uids.iter().any(|u| {
                            if let Some(pref) = u.strip_prefix("proj:") {
                                removed.iter().any(|r| r == pref)
                            } else {
                                dropped_uids.contains(&u.as_str())
                            }
                        })
                    }
                    DecoratorKind::Contribute => reads_dropped(d.strs("partition_refs")),
                    DecoratorKind::Temporalize => {
                        let own_date_filter = p.filters.iter().any(|f| {
                            semantic.field_by_uid(&f.field_uid, f.field_kind).map(Field::is_date).unwrap_or(false)
                        });
                        !has_date_filter && !keeps_date && !own_date_filter
                    }
                    _ => false,
                });
                let lod_plain_fixed_dropped = !p.is_calculation()
                    && matches!(&p.lod, Some(zsql_spec::Lod { kind: zsql_spec::LodKind::Fixed(dims), .. }) if dims.iter().any(|d| dropped_uids.contains(&d.field_uid.as_str())));
                let calc = p.is_calculation()
                    && (p.projection_refs.iter().any(|r| removed_names.contains(&r.trim().to_lowercase()))
                        || (p.dimension_refs.iter().any(|u| dropped_uids.contains(&u.as_str()))
                            && !all_dropped_dims_aggregated(semantic, p, &dropped_uids, &names)));
                decorated || calc || lod_plain_fixed_dropped
            })
            .collect();
        if newly.is_empty() {
            break;
        }
        for p in newly {
            absent.push(column(p));
            removed.push(p.reference.clone());
        }
    }
    let removed_names: Vec<String> =
        detail.projections.iter().filter(|p| removed.contains(&p.reference)).map(|p| column(p).trim().to_lowercase()).collect();
    query.projections.retain(|p| !removed.contains(&p.reference));
    query.order_by.retain(|ob| !removed.contains(&ob.projection_ref));
    if !query.projections.iter().any(|p| !p.hidden) {
        return Err(Error::Resolution(format!(
            "totals: the level [{}] leaves nothing to compute: {} cannot be computed without the dimensions it drops",
            level.names.join(", "),
            absent.join(", ")
        )));
    }
    for p in query.projections.iter_mut() {
        // A template reading a column the level leaves out gives way to
        // the column's own format.
        let reads_removed = |v: &Option<Value>| {
            v.as_ref()
                .map(|v| zsql_semantic::presentation::reads(v).iter().any(|n| removed_names.contains(&n.trim().to_lowercase())))
                .unwrap_or(false)
        };
        if reads_removed(&p.format) {
            p.format = None;
        }
        if reads_removed(&p.display_type) {
            p.display_type = None;
        }
    }
    // A segment applied only to projections the level leaves out goes with them.
    query.segments.retain_mut(|s| {
        let had = s.links.len();
        s.links.retain(|l| !matches!(&l.target, LinkTarget::Projection(r) if removed.contains(r)));
        had == 0 || !s.links.is_empty()
    });

    Ok(LevelQuery { query, absent, dropped_filters })
}

/// Whether every dropped dimension referenced by `p` sits inside a grouping
/// aggregate call (so `decompose.rs` lifts or auto-includes it at the coarser
/// total level).
fn all_dropped_dims_aggregated(semantic: &SemanticModel, p: &Projection, dropped_uids: &[&str], aggregates: &[&str]) -> bool {
    if p.calc_kind != Some(CalcKind::Aggregate) {
        return false;
    }
    let Some(sql) = p.sql.as_deref() else { return false };
    let tokens = zsql_spec::expr::tokenize(sql, "\"@exp\"");
    let (spans, _) = zsql_spec::expr::analyze_aggregates(sql, aggregates, "\"@exp\"");
    if spans.is_empty() {
        return false;
    }
    let dropped_names: Vec<String> = dropped_uids
        .iter()
        .filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension)))
        .map(|f| f.name.trim().to_lowercase())
        .collect();
    for tok in &tokens {
        if let zsql_spec::expr::TokenKind::BracketRef { name, tag } = &tok.kind {
            if *tag != zsql_spec::expr::RefTag::Measure && dropped_names.contains(&name.trim().to_lowercase()) {
                if !spans.iter().any(|s| tok.start >= s.start && tok.end <= s.end) {
                    return false;
                }
            }
        }
    }
    true
}

fn column_of(semantic: &SemanticModel, p: &Projection) -> String {
    let name = p.field_uid.as_deref().and_then(|u| semantic.field_by_uid(u, p.field_kind)).map(|f| f.name.as_str());
    zsql_spec::spec::derived_alias(p, name)
}

enum Pruned {
    Keep(Tree),
    /// The node is gone; these are its leaves.
    Drop(Vec<String>),
}

/// The tree without the dropped leaves. A dropped leaf under `and` goes
/// alone; under `or` it takes the whole group, since `x or <anything>`
/// without the anything is narrower than the detail's.
fn prune(tree: Tree, dropped: &dyn Fn(&str) -> bool) -> Pruned {
    match tree {
        Tree::Leaf(r) if dropped(&r) => Pruned::Drop(vec![r]),
        Tree::Leaf(r) => Pruned::Keep(Tree::Leaf(r)),
        Tree::Group(op, kids) => {
            let or = op.eq_ignore_ascii_case("or");
            let mut kept = Vec::new();
            let mut gone = Vec::new();
            for k in kids {
                match prune(k, dropped) {
                    Pruned::Keep(t) => kept.push(t),
                    Pruned::Drop(refs) => gone.extend(refs),
                }
            }
            if or && !gone.is_empty() || kept.is_empty() && !gone.is_empty() {
                for t in &kept {
                    leaves(t, &mut gone);
                }
                return Pruned::Drop(gone);
            }
            Pruned::Keep(Tree::Group(op, kept))
        }
    }
}

fn leaves(t: &Tree, out: &mut Vec<String>) {
    match t {
        Tree::Leaf(r) => out.push(r.clone()),
        Tree::Group(_, kids) => kids.iter().for_each(|k| leaves(k, out)),
    }
}

/// A dropped filter as a caller would write it.
fn filter_value(semantic: &SemanticModel, projections: &[Projection], f: &Filter) -> Value {
    let field_name = |uid: &str, kind: Option<FieldKind>, target_proj: Option<&str>| -> String {
        if let Some(pref) = target_proj {
            if let Some(p) = projections.iter().find(|p| p.reference == pref) {
                if let Some(a) = &p.alias {
                    return a.clone();
                }
            }
        }
        semantic.field_by_uid(uid, kind).map(|x| x.name.clone()).unwrap_or_else(|| uid.to_string())
    };
    let mut v = json!({
        "field": field_name(&f.field_uid, f.field_kind, f.target_projection.as_deref()),
        "predicate": f.predicate
    });
    if let Some(x) = &f.filter_value {
        v["value"] = json!(x);
    }
    if let Some(x) = &f.filter_value_end {
        v["value_end"] = json!(x);
    }
    if let Some(o) = &f.value_field {
        v["value_field"] = json!(field_name(&o.field_uid, Some(o.field_kind), o.target_projection.as_deref()));
    }
    if let Some(o) = &f.value_end_field {
        v["value_end_field"] = json!(field_name(&o.field_uid, Some(o.field_kind), o.target_projection.as_deref()));
    }
    v
}
