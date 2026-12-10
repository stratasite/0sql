//! Rails `Planner::Segmentation`: which segment links and projection-scoped
//! filters apply to a component, resolved through provenance, and the
//! `SliceSignature`s that decide whether two measures may share an aggregation.

use crate::dag::{ExtraWhereClause, Node};
use crate::resolved::{FilledTree, ResolvedFilter, ResolvedProjection, ResolvedQuery};
use std::rc::Rc;
use zsql_semantic::{Field, Id};
use zsql_spec::LinkMode;

pub type Signature = Vec<(usize, LinkMode)>;

/// Projection-scoped filters carried by a measure projection or calculation.
#[derive(Debug, Clone)]
pub struct SliceFilters<'a> {
    pub filters: Vec<Rc<ResolvedFilter<'a>>>,
    pub filter_tree: Option<FilledTree>,
    pub override_filters: bool,
    /// Specific field ids whose query-level filters are overridden. When
    /// `override_filters` is true and this is empty, all fields referenced by
    /// `filters` are overridden.
    pub overridden_field_ids: Vec<Id>,
    pub extra_where: Vec<ExtraWhereClause<'a>>,
}

impl<'a> SliceFilters<'a> {
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty() && !self.override_filters && self.extra_where.is_empty()
    }

    pub fn overridden_ids(&self) -> Vec<Id> {
        if !self.override_filters {
            return vec![];
        }
        if !self.overridden_field_ids.is_empty() {
            return self.overridden_field_ids.clone();
        }
        let mut ids = Vec::new();
        for f in &self.filters {
            for fld in f.fields() {
                if !ids.contains(&fld.id) {
                    ids.push(fld.id);
                }
            }
        }
        ids
    }

    /// Every dimension field referenced by this slice's filters and `extra_where`.
    pub fn dimension_fields(&self) -> Vec<&'a Field> {
        let mut out: Vec<&'a Field> = Vec::new();
        for f in &self.filters {
            for fld in f.fields().filter(|x| x.is_dimension()) {
                if !out.iter().any(|x| x.id == fld.id) {
                    out.push(fld);
                }
            }
        }
        for ew in &self.extra_where {
            for fld in &ew.fields {
                if fld.is_dimension() && !out.iter().any(|x| x.id == fld.id) {
                    out.push(fld);
                }
            }
        }
        out
    }

    /// Canonical, `fid`-independent key so two projections with the exact same
    /// filters (e.g. `US Revenue` and `US Margin`) share one forked CTE.
    pub fn canonical_key(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let desc = |fid: usize| -> String {
            match self.filters.iter().find(|f| f.fid == fid) {
                Some(f) => {
                    let others: Vec<String> = f.others.iter().map(|o| o.id.to_string()).collect();
                    format!(
                        "{}:{}:{:?}:{:?}:{:?}:[{}]",
                        f.field.id,
                        f.def.predicate.name(),
                        f.def.filter_value,
                        f.def.filter_value_end,
                        f.def.top_n_measure,
                        others.join(",")
                    )
                }
                None => format!("missing:{fid}"),
            }
        };
        fn render_tree(t: &FilledTree, desc: &dyn Fn(usize) -> String) -> String {
            match t {
                FilledTree::Leaf(fid) => desc(*fid),
                FilledTree::Group(op, kids) => {
                    let mut parts: Vec<String> = kids.iter().map(|k| render_tree(k, desc)).collect();
                    parts.sort();
                    format!("{}({})", op.to_ascii_lowercase(), parts.join(","))
                }
            }
        }
        let tree_part = match &self.filter_tree {
            Some(t) => render_tree(t, &desc),
            None => {
                let mut parts: Vec<String> = self.filters.iter().map(|f| desc(f.fid)).collect();
                parts.sort();
                format!("and({})", parts.join(","))
            }
        };
        let mut ew: Vec<&str> = self.extra_where.iter().map(|w| w.sql.as_str()).collect();
        ew.sort();
        let mut ov = self.overridden_ids();
        ov.sort();
        format!("f={tree_part}|ov={:?}|ew={}", ov, ew.join(";"))
    }
}

/// Unified bucketing key for `segment_fork.rs`, `contribution.rs`, and `temporal.rs`:
/// combines segment links with projection-scoped filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SliceSignature {
    pub segments: Signature,
    pub filter_key: String,
}

impl SliceSignature {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.filter_key.is_empty()
    }
    pub fn has_filters(&self) -> bool {
        !self.filter_key.is_empty()
    }
}

/// The links on the first persisted, linked projection up the source chain
/// (or on `p` itself when explicitly attached by `segment_fork`).
pub fn component_links<'a>(p: &Rc<ResolvedProjection<'a>>) -> Vec<(usize, LinkMode)> {
    let mut current = Some(p.clone());
    let mut seen: Vec<usize> = Vec::new();
    while let Some(c) = current {
        if seen.contains(&c.pid) {
            break;
        }
        seen.push(c.pid);
        if !c.links.is_empty() && (c.persisted || c.is_filtered()) {
            return c.links.clone();
        }
        current = c.source();
    }
    vec![]
}

/// Projection-scoped filters on `p`, walking up `source()` if `p` is a
/// derived static projection.
pub fn component_filters<'a>(p: &Rc<ResolvedProjection<'a>>) -> Option<SliceFilters<'a>> {
    let mut current = Some(p.clone());
    let mut seen: Vec<usize> = Vec::new();
    while let Some(c) = current {
        if seen.contains(&c.pid) {
            break;
        }
        seen.push(c.pid);
        if c.is_filtered() {
            return Some(SliceFilters {
                filters: c.filters.clone(),
                filter_tree: c.filter_tree.clone(),
                override_filters: c.def.override_filters,
                overridden_field_ids: vec![],
                extra_where: c.extra_where.clone(),
            });
        }
        current = c.source();
    }
    None
}

pub fn signature_for(links: &[(usize, LinkMode)]) -> Signature {
    let mut v: Vec<(usize, LinkMode)> = links.to_vec();
    v.sort();
    v.dedup();
    v
}

pub fn signature<'a>(p: &Rc<ResolvedProjection<'a>>) -> Signature {
    signature_for(&component_links(p))
}

pub fn slice_signature<'a>(p: &Rc<ResolvedProjection<'a>>) -> SliceSignature {
    let segments = signature(p);
    let filter_key = component_filters(p).map(|sf| sf.canonical_key()).unwrap_or_default();
    SliceSignature { segments, filter_key }
}

/// The union of segment links over a node's measure components.
pub fn node_signature(node: &Node) -> Signature {
    let links: Vec<(usize, LinkMode)> = node.projections.iter().filter(|p| p.is_measure()).flat_map(|p| component_links(&p.proj)).collect();
    signature_for(&links)
}

/// The combined slice signature of a node (segment links + projection filters).
pub fn node_slice_signature(node: &Node) -> SliceSignature {
    let segments = node_signature(node);
    let filter_key = node
        .projections
        .iter()
        .filter(|p| p.is_measure())
        .find_map(|p| component_filters(&p.proj).map(|sf| sf.canonical_key()))
        .unwrap_or_default();
    SliceSignature { segments, filter_key }
}

/// Every key dimension any of the query's segments demands, measure-level included.
pub fn all_key_dimensions<'a>(q: &ResolvedQuery<'a>) -> Vec<&'a Field> {
    let mut out: Vec<&Field> = q.query_level_key_dimensions();
    for p in q.projections.iter().filter(|p| p.is_measure() || p.is_calculation()) {
        for (sid, _) in component_links(p) {
            if let Some(s) = q.segment(sid) {
                for f in s.key_dimensions() {
                    if !out.iter().any(|x| x.id == f.id) {
                        out.push(f);
                    }
                }
            }
        }
    }
    out
}

/// Key dimensions demanded by a projection's own links and the query-level ones.
pub fn keys_for<'a>(p: &Rc<ResolvedProjection<'a>>, q: &ResolvedQuery<'a>) -> Vec<&'a Field> {
    let mut out: Vec<&Field> = Vec::new();
    let mut sids: Vec<usize> = component_links(p).iter().map(|(s, _)| *s).collect();
    sids.dedup();
    for sid in sids {
        if let Some(s) = q.segment(sid) {
            for f in s.key_dimensions() {
                if !out.iter().any(|x| x.id == f.id) {
                    out.push(f);
                }
            }
        }
    }
    for f in q.query_level_key_dimensions() {
        if !out.iter().any(|x| x.id == f.id) {
            out.push(f);
        }
    }
    out
}
