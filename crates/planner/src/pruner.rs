//! Rails `Planner::Universe::Pruner`: ranking candidate universes or
//! subtrees for a field set, and cutting the set to the minimum that covers it.

use crate::resolved::ResolvedFilter;
use crate::sql::dates::{shift_instant, Shift};
use crate::universe::{Base, Model, Subtree};
use crate::visitors::temporal::EarlierSpan;
use crate::{Error, Result};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use zsql_semantic::{Field, Id, Predicate, SemanticModel, Table};

/// Sort ascending on: hints hit, dimensions covered, partition score, tier,
/// measures covered, cost, local fields, then the model's string for stability.
/// `earlier` are the spans the query's comparisons move the filters to.
pub fn sort_for_max_hints_and_dims<M: Model>(
    mut models: Vec<M>,
    measures: &[&Field],
    dimensions: &[&Field],
    hints: &[&Table],
    filters: &[Rc<ResolvedFilter>],
    earlier: &[EarlierSpan],
    semantic: &SemanticModel,
) -> Vec<M> {
    let measure_ids: HashSet<Id> = measures.iter().map(|f| f.id).collect();
    let dimension_ids: HashSet<Id> = dimensions.iter().map(|f| f.id).collect();
    let hint_ids: HashSet<Id> = hints.iter().map(|t| t.id).collect();
    let all_field_ids: HashSet<Id> = measure_ids.union(&dimension_ids).copied().collect();

    let key = |m: &M| {
        let hint_count = m.hint_count(&hint_ids) as i64;
        let dim_count = m.dimension_count(&dimension_ids) as i64;
        let measure_count = m.measure_count(&measure_ids) as i64;
        let local = all_field_ids.intersection(m.local_field_ids()).count() as i64;
        (
            -hint_count,
            -dim_count,
            -partition_score(m.root(), filters, earlier, semantic),
            m.tier(),
            -measure_count,
            m.cost(),
            -local,
            m.identity(),
        )
    };
    models.sort_by_cached_key(key);
    models
}

/// Rails pops measures off a stack, so it walks them last to first; each
/// picks the first model holding it. Dimensions follow when given. Then
/// unique, ordered by cost and string.
pub fn prune_to_minimum<M: Model + Clone>(models: Vec<M>, measures: &[&Field], dimensions: &[&Field]) -> Result<Vec<M>> {
    let said: Vec<String> = dimensions.iter().map(|d| d.name.clone()).collect();
    prune_to_minimum_saying(models, measures, dimensions, &said)
}

/// [`prune_to_minimum`], with the query's dimensions as a refusal names
/// them. A query's own tables are picked by its measures alone, so the
/// dimensions it prunes by are none; the ones the person asked for are
/// still what the refusal has to name, or it says "()" and nothing a
/// person or an agent can act on.
pub fn prune_to_minimum_saying<M: Model + Clone>(
    models: Vec<M>,
    measures: &[&Field],
    dimensions: &[&Field],
    said: &[String],
) -> Result<Vec<M>> {
    let mut pruned: Vec<M> = Vec::new();
    if measures.is_empty() {
        let first = models.first().cloned().ok_or_else(|| {
            let names: Vec<&str> = dimensions.iter().map(|d| d.name.as_str()).collect();
            Error::Resolution(format!("no table reaches every dimension of the query together: {}", names.join(", ")))
        })?;
        pruned.push(first);
    } else {
        for m in measures.iter().rev() {
            let u = models
                .iter()
                .find(|u| u.has_field(m.id))
                .cloned()
                .ok_or_else(|| {
                    Error::Resolution(format!(
                        "no table holding the measure {} reaches every dimension of the query ({}); it may need a join path, or the dimensions may belong to different tables",
                        m.name,
                        said.join(", ")
                    ))
                })?;
            pruned.push(u);
        }
        for d in dimensions.iter().rev() {
            let u = models
                .iter()
                .find(|u| u.has_field(d.id))
                .cloned()
                .ok_or_else(|| Error::Resolution(format!("Could not find Universe for dimension: {}, id: {}", d.name, d.id)))?;
            pruned.push(u);
        }
    }
    let mut seen = HashSet::new();
    pruned.retain(|m| seen.insert(m.identity()));
    pruned.sort_by_cached_key(|m| (m.cost(), m.identity()));
    Ok(pruned)
}

/// Rails `sort_paths_for_max_hints_and_dims`: the universe's paths grouped
/// by join path, each subtree keeping only the requested fields' paths.
pub fn sort_paths_for_max_hints_and_dims<'a>(
    semantic: &'a SemanticModel,
    base: Arc<Base<'a>>,
    measures: &[&Field],
    dimensions: &[&Field],
    hints: &[&Table],
) -> Vec<Subtree<'a>> {
    let field_ids: HashSet<Id> = measures.iter().chain(dimensions.iter()).map(|f| f.id).collect();
    let subtrees: Vec<Subtree<'a>> = base
        .groups()
        .iter()
        .map(|g| {
            let kept = g.paths.iter().copied().filter(|p| field_ids.contains(&p.field_id)).collect();
            Subtree::from_group(base.clone(), g, kept)
        })
        .collect();
    sort_for_max_hints_and_dims(subtrees, measures, dimensions, hints, &[], &[], semantic)
}

/// +1 per dimension filter inside a root-table partition, -1 outside, 0 when unrelated.
/// A date filter is inside only when every span a comparison moves it to
/// is inside too: the table has to hold both periods.
pub fn partition_score(root: &Table, filters: &[Rc<ResolvedFilter>], earlier: &[EarlierSpan], semantic: &SemanticModel) -> i64 {
    if filters.is_empty() {
        return 0;
    }
    let parts: Vec<_> = semantic.snapshot().partitions.iter().filter(|p| p.table_id == root.id).collect();
    if parts.is_empty() {
        return 0;
    }
    let mut score = 0;
    for part in parts {
        // A comparison has no value to place inside or outside a partition.
        for f in filters.iter().filter(|f| !f.is_comparison()) {
            if f.field.id == part.dimension_id {
                let held = within_partition(part, f) && shifts_of(f, earlier).all(|s| date_within_partition_shifted(part, f, Some(s)));
                score += if held { 1 } else { -1 };
            }
        }
    }
    score
}

fn shifts_of<'e>(f: &ResolvedFilter, earlier: &'e [EarlierSpan]) -> impl Iterator<Item = Shift> + 'e {
    let fid = f.fid;
    earlier.iter().filter(move |e| e.fid == fid).map(|e| e.shift)
}

/// The comparisons, by projection alias, whose earlier span of a filter on
/// one of `root`'s date partitions falls outside it, each with the
/// partition: the earlier period reads rows the table does not declare.
pub fn earlier_outside<'s>(
    root: &Table,
    filters: &[Rc<ResolvedFilter>],
    earlier: &[EarlierSpan],
    semantic: &'s SemanticModel,
) -> Vec<(String, &'s zsql_semantic::Partition)> {
    let mut out: Vec<(String, &zsql_semantic::Partition)> = Vec::new();
    for part in semantic.snapshot().partitions.iter().filter(|p| p.table_id == root.id) {
        for f in filters.iter().filter(|f| f.is_date() && f.field.id == part.dimension_id) {
            for e in earlier.iter().filter(|e| e.fid == f.fid) {
                if !date_within_partition_shifted(part, f, Some(e.shift)) && !out.iter().any(|(a, p)| *a == e.projection && p.id == part.id)
                {
                    out.push((e.projection.clone(), part));
                }
            }
        }
    }
    out
}

/// `root`'s partitions on a date dimension none of `filters` bounds: a
/// comparison reads the earlier period of its first buckets from before
/// the range the table declares.
pub fn unbounded_date_partitions<'s>(
    root: &Table,
    filters: &[Rc<ResolvedFilter>],
    semantic: &'s SemanticModel,
) -> Vec<&'s zsql_semantic::Partition> {
    semantic
        .snapshot()
        .partitions
        .iter()
        .filter(|p| p.table_id == root.id)
        .filter(|p| semantic.field(p.dimension_id).map(|f| f.is_date()).unwrap_or(false))
        .filter(|p| !filters.iter().any(|f| f.is_date() && f.field.id == p.dimension_id))
        .collect()
}

/// Rails `Partition#within_partition_range?`, for numeric and date range
/// partitions; a list partition holds the filter when every value the
/// filter wants is listed.
fn within_partition(part: &zsql_semantic::Partition, f: &ResolvedFilter) -> bool {
    if part.predicate == Predicate::InList {
        let listed: HashSet<String> = part.filter_value.as_deref().map(split_list).unwrap_or_default().into_iter().collect();
        let wanted: Vec<String> = match (f.def.predicate, f.def.filter_value.as_deref()) {
            (Predicate::Equals, Some(v)) => vec![v.trim().to_lowercase()],
            (Predicate::InList, Some(v)) => split_list(v),
            _ => return false,
        };
        return !wanted.is_empty() && wanted.iter().all(|v| listed.contains(v));
    }
    let numeric = f
        .field
        .data_type
        .map(|d| matches!(d, zsql_semantic::DataType::Integer | zsql_semantic::DataType::Decimal | zsql_semantic::DataType::Bigint));
    if numeric != Some(true) && f.field.is_date() {
        return date_within_partition(part, f);
    }
    let to_num = |v: &Option<String>| -> Option<f64> {
        let v = v.as_deref()?;
        if numeric == Some(true) {
            v.trim().parse::<f64>().ok()
        } else {
            crate::sql::dates::parse_fixed(v).map(|d| d.and_utc().timestamp() as f64)
        }
    };
    let (Some(lo_raw), hi_raw) = (to_num(&part.filter_value), to_num(&part.filter_value_end)) else { return false };
    let day = if numeric == Some(true) { 1.0 } else { 86400.0 };
    let (lo, hi) = match part.predicate {
        Predicate::Between => (lo_raw, hi_raw.unwrap_or(f64::INFINITY)),
        Predicate::GreaterThan => (lo_raw + day, f64::INFINITY),
        Predicate::GreaterThanOrEqualTo => (lo_raw, f64::INFINITY),
        Predicate::LessThan | Predicate::LessThanOrEqualTo => (f64::NEG_INFINITY, lo_raw),
        _ => return false,
    };
    let Some(fv) = to_num(&f.def.filter_value) else { return false };
    let cover = |x: f64| x >= lo && x <= hi;
    match f.def.predicate {
        Predicate::Between => cover(fv) && to_num(&f.def.filter_value_end).map(cover).unwrap_or(false),
        Predicate::GreaterThan => (fv + day) >= lo && hi == f64::INFINITY,
        Predicate::GreaterThanOrEqualTo => fv >= lo && hi == f64::INFINITY,
        Predicate::LessThan | Predicate::LessThanOrEqualTo => lo == f64::NEG_INFINITY && fv <= hi,
        Predicate::Equals => cover(fv),
        Predicate::DoesNotEqual => !cover(fv),
        _ => false,
    }
}

/// A date range partition holds a date filter when the filter's whole
/// span lies inside it, both read as half-open periods.
fn date_within_partition(part: &zsql_semantic::Partition, f: &ResolvedFilter) -> bool {
    date_within_partition_shifted(part, f, None)
}

/// [`date_within_partition`] for the filter's span moved back by `shift`.
fn date_within_partition_shifted(part: &zsql_semantic::Partition, f: &ResolvedFilter, shift: Option<Shift>) -> bool {
    use crate::sql::dates::{period, Period, WeekStart};
    use chrono::{Duration, NaiveDateTime};
    // Partitions are planned before the dialect is laid over; Monday weeks.
    let at = |v: &Option<String>| -> Option<Period> { period(v.as_deref()?, WeekStart::Monday) };
    // The end a period stops before; an instant includes itself.
    let stop = |p: Period| if p.is_instant() { p.end + Duration::seconds(1) } else { p.end };
    let (min, max) = (NaiveDateTime::MIN, NaiveDateTime::MAX);
    let Some(pv) = at(&part.filter_value) else { return false };
    let (lo, hi) = match part.predicate {
        Predicate::Between => match at(&part.filter_value_end) {
            Some(e) => (pv.start, stop(e)),
            None => (pv.start, max),
        },
        Predicate::GreaterThan => (stop(pv), max),
        Predicate::GreaterThanOrEqualTo => (pv.start, max),
        Predicate::LessThan => (min, pv.start),
        Predicate::LessThanOrEqualTo => (min, stop(pv)),
        _ => return false,
    };
    let Some(fv) = at(&f.def.filter_value) else { return false };
    // A comparison reads a relative value as the day it starts on.
    let fv = match f.def.predicate {
        Predicate::Equals | Predicate::Between => fv,
        _ if f.def.filter_value.as_deref().is_some_and(crate::sql::dates::is_dynamic) && !fv.is_instant() => {
            Period { start: fv.start, end: fv.start + Duration::days(1), grain: fv.grain }
        }
        _ => fv,
    };
    let (from, to) = match f.def.predicate {
        Predicate::Equals => (fv.start, stop(fv)),
        Predicate::Between => match at(&f.def.filter_value_end) {
            Some(e) => (fv.start, stop(e)),
            None => return false,
        },
        Predicate::GreaterThan => (stop(fv), max),
        Predicate::GreaterThanOrEqualTo => (fv.start, max),
        Predicate::LessThan => (min, fv.start),
        Predicate::LessThanOrEqualTo => (min, stop(fv)),
        _ => return false,
    };
    // An open end stays open.
    let back = |t: NaiveDateTime| match shift {
        Some(s) if t != min && t != max => shift_instant(t, s),
        _ => t,
    };
    lo <= back(from) && back(to) <= hi
}

/// A list value's entries as the SQL visitor splits them (quotes honored),
/// trimmed and lower-cased.
fn split_list(value: &str) -> Vec<String> {
    crate::visitors::sql::split_list(value)
        .iter()
        .map(|v| v.trim().trim_matches(|c| c == '\'' || c == '"').trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zsql_semantic::Partition;

    fn field(data_type: &str) -> Field {
        serde_json::from_value(serde_json::json!({
            "id": 1, "uid": "region", "name": "Region", "type": "Semantic::Dimension", "data_type": data_type,
            "format": null, "exclusion_type": null, "inclusions": null,
            "extended_blend_group": null, "snapshot": null, "description": null
        }))
        .unwrap()
    }

    fn filter<'a>(field: &'a Field, predicate: Predicate, value: &str, end: Option<&str>) -> ResolvedFilter<'a> {
        ResolvedFilter::new(
            0,
            zsql_spec::Filter {
                reference: "f0".into(),
                field_uid: field.uid.clone(),
                field_kind: Some(field.kind),
                predicate,
                filter_value: Some(value.into()),
                filter_value_end: end.map(str::to_string),
                top_n_measure: None,
                value_field: None,
                value_end_field: None,
                ordinal: 0,
                source_ref: None,
                target_projection: None,
                partition_by: Vec::new(),
                top_n_direction: None,
                top_n_with_ties: false,
                top_n_measure_proj: None,
            },
            field,
        )
    }

    fn partition(predicate: Predicate, value: &str, end: Option<&str>) -> Partition {
        Partition {
            id: 1,
            table_id: 1,
            dimension_id: 1,
            predicate,
            filter_value: Some(value.into()),
            filter_value_end: end.map(str::to_string),
        }
    }

    #[test]
    fn list_partition_holds_listed_values_only() {
        let f = field("string");
        let p = partition(Predicate::InList, "US, 'EU', apac", None);
        assert!(within_partition(&p, &filter(&f, Predicate::Equals, "eu", None)));
        assert!(within_partition(&p, &filter(&f, Predicate::InList, "us,APAC", None)));
        assert!(!within_partition(&p, &filter(&f, Predicate::InList, "us,latam", None)));
        assert!(!within_partition(&p, &filter(&f, Predicate::DoesNotEqual, "us", None)));
        assert!(!within_partition(&p, &filter(&f, Predicate::GreaterThan, "1", None)));
    }

    #[test]
    fn range_partitions_cover_comparison_filters() {
        let f = field("integer");
        let ge = partition(Predicate::GreaterThanOrEqualTo, "2020", None);
        assert!(within_partition(&ge, &filter(&f, Predicate::GreaterThan, "2021", None)));
        assert!(within_partition(&ge, &filter(&f, Predicate::Between, "2020", Some("2024"))));
        assert!(!within_partition(&ge, &filter(&f, Predicate::Between, "2019", Some("2024"))));
        assert!(!within_partition(&ge, &filter(&f, Predicate::LessThan, "2024", None)));
        let gt = partition(Predicate::GreaterThan, "2020", None);
        assert!(!within_partition(&gt, &filter(&f, Predicate::Equals, "2020", None)));
        assert!(within_partition(&gt, &filter(&f, Predicate::Equals, "2021", None)));
        let le = partition(Predicate::LessThanOrEqualTo, "2020", None);
        assert!(within_partition(&le, &filter(&f, Predicate::LessThan, "2019", None)));
        assert!(!within_partition(&le, &filter(&f, Predicate::GreaterThan, "2000", None)));
    }
}
