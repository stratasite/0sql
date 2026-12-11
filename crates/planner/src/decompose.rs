//! Calculation decomposition pass: replaces the legacy whole-formula `lift.rs`
//! with per-aggregate-call decomposition (`CalcKind::Aggregate`) and the
//! `CalcKind::PostAgg` projected-dimension guard.
//!
//! For every outermost grouping aggregate call inside a `CalcKind::Aggregate`
//! calculation:
//! 1. Pure-dimension and zero-field aggregates (`count(distinct [Dim])`,
//!    `count(*)`, `sum(1)`) lift to synthetic measures (`synmsr:`).
//! 2. Identity shortcuts (`sum([Sum|Count])`, `avg([Avg])`, `min([Min])`,
//!    `max([Max])`) collapse directly to the measure reference.
//! 3. Linear `sum(c1 * [A] ± c2 * [B] ± c)` distributes with an all-NULL
//!    guard (and single-table `c * count(*)` for additive constants).
//! 4. Pure Structure Default Grain (Rules 4a–4d):
//!    - 4a (`[M]` value-only) and 4b (`[M]` in predicate, no entity dim in
//!      target): row-grain pushdown, unwrapping `sum`/`min`/`max` for any
//!      outer aggregate, unwrapping `avg` for same-aggregate conditional
//!      `avg(case when ... then [Avg] end)`, and mapping `count(*)`/`count(e)`
//!      inside conditional `sum(case when ...)`.
//!    - 4c (`[M]` in predicate with entity dim(s) `E` in target): isolated
//!      2-stage auto-`include: E` sub-graph (`visitors::auto_include`), pushing
//!      top-level pure-dimension `AND` conjuncts to inner `WHERE`.
//!    - 4d (condition-only dim coupled with measure predicate across `OR` or
//!      multiple `WHEN` branches): refused cleanly.

use crate::universe::Universes;
use crate::{Error, InferredLod, Result};
use serde_json::json;
use std::collections::HashSet;
use zsql_dialect::Dialects;
use zsql_semantic::{DataType, Expression, Field, FieldKind, Id, Path, SemanticModel};
use zsql_spec::expr::{
    analyze_aggregates, tokenize, unwrap_simple_aggregate, AggregateSpan, RefTag, SimpleAggregate, Token, TokenKind,
};
use zsql_spec::{CalcKind, DecoratorKind, Lod, LodDim, LodKind, LodQueryFilters, Projection, ProjectionKind, Query};

/// What every synthetic measure's name and uid start with. No spec can
/// name one: lowering resolves a spec against the model before any exists.
pub const SYNTHETIC_MEASURE: &str = "synmsr:";

/// What every synthetic dimension's name and uid start with (`lod: "row"`
/// non-aggregating expressions and `lod: fixed` entity attributes).
pub const SYNTHETIC_DIMENSION: &str = "syndir:";

/// Explicit LOD specifications emitted by `decompose.rs` and realized by `visitors::lod`.
#[derive(Debug, Clone)]
pub enum LodSpec {
    /// `lod: {"include": [...]}` — inner aggregation at `query_dims ∪ include_dims`,
    /// rolled up via `outer_sql` grouped by `query_dims`.
    Include {
        field_id: Id,
        calc_alias: String,
        include_dims: Vec<LodDim>,
        measure_uids: Vec<String>,
        outer_sql: String,
        outer_dim_uids: Vec<String>,
        outer_measure_uids: Vec<String>,
        query_filters: LodQueryFilters,
    },
    /// `lod: {"exclude": [...]}` — coarser aggregation at `query_dims − exclude_dims`.
    Exclude {
        proj_ref: String,
        placeholder_field_id: Option<Id>,
        calc_alias: String,
        exclude_dims: Vec<LodDim>,
        measure_uids: Vec<String>,
        dim_uids: Vec<String>,
        calc_sql: Option<String>,
        query_filters: LodQueryFilters,
    },
    /// `lod: {"fixed": [...]}` Sub-mode 2 — coarse measure or calc with `fixed_dims ⊆ query_dims`
    /// (including `fixed: []` grand total).
    FixedCoarse {
        proj_ref: String,
        placeholder_field_id: Option<Id>,
        calc_alias: String,
        fixed_dims: Vec<LodDim>,
        measure_uids: Vec<String>,
        dim_uids: Vec<String>,
        calc_sql: Option<String>,
        query_filters: LodQueryFilters,
    },
    /// `lod: {"fixed": [...]}` Sub-mode 3 — aggregating calc with entity `fixed_dims ⊄ query_dims`.
    FixedRollup {
        field_id: Id,
        calc_alias: String,
        fixed_dims: Vec<LodDim>,
        measure_uids: Vec<String>,
        outer_sql: String,
        outer_dim_uids: Vec<String>,
        outer_measure_uids: Vec<String>,
        query_filters: LodQueryFilters,
    },
    /// `lod: {"fixed": [...]}` Sub-mode 1 — non-aggregating entity attribute (`CalcKind::Dimension`).
    FixedEntity {
        field_id: Id,
        calc_alias: String,
        fixed_dims: Vec<LodDim>,
        measure_uids: Vec<String>,
        dim_uids: Vec<String>,
        entity_sql: String,
        query_filters: LodQueryFilters,
    },
}

/// A pure-dimension SQL predicate extracted from a Rule 4c `CASE WHEN` / `FILTER`
/// to be pushed into the inner CTE's `WHERE` clause.
#[derive(Debug, Clone)]
pub struct ExtraWhere {
    pub sql: String,
    pub dimension_uids: Vec<String>,
}

/// Specification for an isolated 2-stage auto-`include: E` sub-graph (Rule 4c).
#[derive(Debug, Clone)]
pub struct AutoIncludeSpec {
    pub field_id: Id,
    pub field_uid: String,
    pub field_name: String,
    pub calc_alias: String,
    pub include_dim_uids: Vec<String>,
    pub measure_uids: Vec<String>,
    pub extra_where: Vec<ExtraWhere>,
    pub outer_sql: String,
    pub outer_dim_uids: Vec<String>,
    pub outer_measure_uids: Vec<String>,
}

/// Output of the decomposition pass: synthetic schema records layered over
/// the semantic model, the rewritten query, any Rule 4c auto-include plans,
/// Rule 4a slice-fork extra WHERE predicates, internal helper projection refs,
/// and `/explain` metadata.
pub struct Decomposed {
    pub fields: Vec<Field>,
    pub expressions: Vec<Expression>,
    pub paths: Vec<Path>,
    pub query: Query,
    pub auto_includes: Vec<AutoIncludeSpec>,
    pub lod_specs: Vec<LodSpec>,
    pub projection_extra_wheres: Vec<(String, ExtraWhere)>,
    pub internal_refs: Vec<String>,
    pub inferred_lods: Vec<InferredLod>,
}

/// Collects the union of aggregate function names across the base dialect and
/// all datasource adapters configured in `semantic`.
pub fn project_aggregates(semantic: &SemanticModel, dialects: &Dialects) -> Result<Vec<String>> {
    let mut aggs = dialects.base().map_err(|e| Error::Resolution(e.to_string()))?.aggregate_functions();
    let mut seen: Vec<&str> = Vec::new();
    for ds in &semantic.snapshot().datasources {
        let adapter = ds.adapter.as_str();
        if seen.contains(&adapter) {
            continue;
        }
        seen.push(adapter);
        if let Ok(d) = dialects.get(adapter) {
            for a in d.aggregate_functions() {
                if !aggs.contains(&a) {
                    aggs.push(a);
                }
            }
        }
    }
    Ok(aggs)
}

/// Decomposes all `CalcKind::Aggregate` calculations and validates every
/// `CalcKind::PostAgg` calculation's projected-dimension guard.
///
/// Returns `Ok(None)` when no synthetic records or query rewrites were needed.
pub fn decompose(
    semantic: &SemanticModel,
    universes: &Universes,
    dialects: &Dialects,
    query: &Query,
) -> Result<Option<Decomposed>> {
    if !query.projections.iter().any(|p| p.is_calculation() || p.has_lod()) {
        return Ok(None);
    }
    let aggregates = project_aggregates(semantic, dialects)?;
    let agg_refs: Vec<&str> = aggregates.iter().map(String::as_str).collect();

    let mut state = State {
        semantic,
        universes,
        dialects,
        agg_refs: &agg_refs,
        next_id: 0,
        hidden_seq: 0,
        fields: vec![],
        expressions: vec![],
        paths: vec![],
        made: vec![],
        auto_includes: vec![],
        lod_specs: vec![],
        projection_extra_wheres: vec![],
        internal_refs: vec![],
        inferred_lods: vec![],
        changed: false,
    };

    let mut out_query = query.clone();
    let calc_order = topo_order_calcs(&out_query, semantic);

    for idx in calc_order {
        let lod = out_query.projections[idx].lod.clone();
        let ck = out_query.projections[idx].calc_kind;
        match (ck, lod) {
            // 1. `lod: "row"` non-aggregating calc -> synthetic row-level dimension (`syndir:`).
            (Some(CalcKind::Dimension), Some(Lod { kind: LodKind::Row, .. })) => {
                decompose_row_dim_calc(&mut state, &mut out_query, idx)?;
            }
            // 2. `lod: fixed(...)` non-aggregating calc -> 1:1 entity-attribute CTE (`FixedEntity`).
            (Some(CalcKind::Dimension), Some(Lod { kind: LodKind::Fixed(dims), query_filters })) => {
                decompose_fixed_entity_calc(&mut state, &mut out_query, idx, dims, query_filters)?;
            }
            // 3. `lod: include(...)` aggregating calc -> unified inner CTE + outer rollup (`Include`).
            (Some(CalcKind::Aggregate), Some(Lod { kind: LodKind::Include(dims), query_filters })) => {
                decompose_lod_include_calc(&mut state, &mut out_query, idx, dims, query_filters)?;
            }
            // 4. `lod: fixed(...)` aggregating calc -> Sub-mode 2 (coarse) if dims ⊆ projected dims, else Sub-mode 3 (entity rollup).
            (Some(CalcKind::Aggregate), Some(Lod { kind: LodKind::Fixed(dims), query_filters })) => {
                if fixed_dims_are_projected(&out_query, &dims) {
                    decompose_calc(&mut state, &mut out_query, idx)?;
                    if out_query.projections[idx].is_calculation() {
                        decompose_postagg_coarse_lod(&mut state, &mut out_query, idx, LodKind::Fixed(dims), query_filters)?;
                    }
                } else {
                    decompose_lod_fixed_rollup_calc(&mut state, &mut out_query, idx, dims, query_filters)?;
                }
            }
            // 5. `lod: exclude(...)` aggregating calc -> decompose inner aggregates, then wrap as coarse `Exclude`.
            (Some(CalcKind::Aggregate), Some(Lod { kind: LodKind::Exclude(dims), query_filters })) => {
                decompose_calc(&mut state, &mut out_query, idx)?;
                if out_query.projections[idx].is_calculation() {
                    decompose_postagg_coarse_lod(&mut state, &mut out_query, idx, LodKind::Exclude(dims), query_filters)?;
                }
            }
            // 6. Non-aggregating `PostAgg` calc with `lod: exclude(...)` or `lod: fixed([])`.
            (Some(CalcKind::PostAgg), Some(Lod { kind: kind @ (LodKind::Exclude(_) | LodKind::Fixed(_)), query_filters })) => {
                decompose_postagg_coarse_lod(&mut state, &mut out_query, idx, kind, query_filters)?;
            }
            // 7. Standard `CalcKind::Aggregate` (no `lod`, or `lod: "row"` overriding 4c).
            (Some(CalcKind::Aggregate), _) => {
                decompose_calc(&mut state, &mut out_query, idx)?;
                if matches!(out_query.projections[idx].lod.as_ref().map(|l| &l.kind), Some(LodKind::Row)) {
                    out_query.projections[idx].lod = None;
                }
            }
            _ => {}
        }
    }

    // Emit `LodSpec::Exclude` / `LodSpec::FixedCoarse` for plain field projections
    // (including `CalcKind::Aggregate` calcs rewritten to synthetic field projections above).
    for p in &out_query.projections {
        if p.is_calculation() || p.field_kind != Some(FieldKind::Measure) {
            continue;
        }
        let Some(lod) = &p.lod else { continue };
        let Some(uid) = p.field_uid.clone() else { continue };
        // Skip placeholders already registered as `Include` / `FixedRollup` / `PostAgg` coarse LOD.
        if state.lod_specs.iter().any(|s| match s {
            LodSpec::Include { field_id, .. } | LodSpec::FixedRollup { field_id, .. } => {
                state.fields.iter().find(|f| f.id == *field_id).is_some_and(|f| f.uid == uid)
            }
            LodSpec::Exclude { proj_ref, .. } | LodSpec::FixedCoarse { proj_ref, .. } => *proj_ref == p.reference,
            LodSpec::FixedEntity { .. } => false,
        }) {
            continue;
        }
        let alias = display_alias(semantic, p);
        match &lod.kind {
            LodKind::Exclude(dims) => {
                state.lod_specs.push(LodSpec::Exclude {
                    proj_ref: p.reference.clone(),
                    placeholder_field_id: None,
                    calc_alias: alias,
                    exclude_dims: dims.clone(),
                    measure_uids: vec![uid],
                    dim_uids: vec![],
                    calc_sql: None,
                    query_filters: lod.query_filters,
                });
                state.changed = true;
            }
            LodKind::Fixed(dims) => {
                state.lod_specs.push(LodSpec::FixedCoarse {
                    proj_ref: p.reference.clone(),
                    placeholder_field_id: None,
                    calc_alias: alias,
                    fixed_dims: dims.clone(),
                    measure_uids: vec![uid],
                    dim_uids: vec![],
                    calc_sql: None,
                    query_filters: lod.query_filters,
                });
                state.changed = true;
            }
            LodKind::Row | LodKind::Include(_) => {}
        }
    }

    // Validate the PostAgg projected-dimension guard on every remaining PostAgg calc
    // (including Aggregate calcs whose outer wrapper became PostAgg).
    for p in &out_query.projections {
        if p.is_calculation() && p.calc_kind == Some(CalcKind::PostAgg) {
            check_postagg_projected_dims(semantic, &out_query, p)?;
        }
    }

    if !state.changed {
        return Ok(None);
    }

    Ok(Some(Decomposed {
        fields: state.fields,
        expressions: state.expressions,
        paths: state.paths,
        query: out_query,
        auto_includes: state.auto_includes,
        lod_specs: state.lod_specs,
        projection_extra_wheres: state.projection_extra_wheres,
        internal_refs: state.internal_refs,
        inferred_lods: state.inferred_lods,
    }))
}

struct MadeField {
    name: String,
    uid: String,
    data_type: String,
    /// Dedup key: sorted `(table_id, sql)` expressions (empty for auto-include placeholders).
    signature: Vec<(Id, String)>,
}

struct State<'a> {
    semantic: &'a SemanticModel,
    universes: &'a Universes<'a>,
    dialects: &'a Dialects,
    agg_refs: &'a [&'a str],
    next_id: Id,
    hidden_seq: usize,
    fields: Vec<Field>,
    expressions: Vec<Expression>,
    paths: Vec<Path>,
    made: Vec<MadeField>,
    auto_includes: Vec<AutoIncludeSpec>,
    lod_specs: Vec<LodSpec>,
    projection_extra_wheres: Vec<(String, ExtraWhere)>,
    internal_refs: Vec<String>,
    inferred_lods: Vec<InferredLod>,
    changed: bool,
}

impl<'a> State<'a> {
    fn fresh(&mut self) -> Id {
        self.next_id -= 1;
        self.next_id
    }

    fn unique_syn_name(&self, base_label: &str) -> (String, String) {
        let mut name = format!("{SYNTHETIC_MEASURE}{base_label}");
        let mut n = 1;
        loop {
            let taken_local = self.made.iter().any(|m| m.name.eq_ignore_ascii_case(&name));
            let taken_model = self.semantic.field_by_name(&name, FieldKind::Measure).is_some();
            if !taken_local && !taken_model {
                let uid = name.to_lowercase();
                return (name, uid);
            }
            n += 1;
            name = format!("{SYNTHETIC_MEASURE}{base_label}#{n}");
        }
    }

    /// Registers (or reuses an identical) synthetic measure defined by per-table
    /// `(table_id, sql, column_refs, dim_ref_ids)` tuples.
    fn register_synthetic(
        &mut self,
        label: &str,
        data_type: &str,
        per_table: Vec<(&'a zsql_semantic::Table, String, Vec<String>, Vec<Id>)>,
    ) -> (Id, String, String) {
        let mut sig: Vec<(Id, String)> = per_table.iter().map(|(t, sql, _, _)| (t.id, sql.clone())).collect();
        sig.sort_by_key(|(tid, _)| *tid);
        if let Some(existing) = self.made.iter().find(|m| m.data_type == data_type && m.signature == sig && !sig.is_empty()) {
            let fid = self.fields.iter().find(|f| f.uid == existing.uid).map(|f| f.id).unwrap_or(0);
            return (fid, existing.uid.clone(), existing.name.clone());
        }
        let (name, uid) = self.unique_syn_name(label);
        let field_id = self.fresh();
        self.fields.push(Field::measure(field_id, uid.clone(), name.clone(), DataType::from_name(data_type)));
        for (table, sql, col_refs, dim_ids) in per_table {
            let eid = self.fresh();
            let pid = self.fresh();
            self.expressions.push(Expression::synthetic(eid, table.id, field_id, sql, col_refs, dim_ids));
            self.paths.push(Path::at_root(pid, table, field_id, FieldKind::Measure));
        }
        self.made.push(MadeField { name: name.clone(), uid: uid.clone(), data_type: data_type.to_string(), signature: sig });
        self.changed = true;
        (field_id, uid, name)
    }

    fn quote_for_table(&self, table: &zsql_semantic::Table) -> String {
        self.semantic
            .datasource(table.datasource_id)
            .and_then(|ds| self.dialects.get(&ds.adapter).ok())
            .and_then(|d| d.get("quote").and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_else(|| "\"@exp\"".to_string())
    }
}

// ------------------------------------------------ topological calc ordering

fn display_alias(semantic: &SemanticModel, p: &Projection) -> String {
    let name = p.field_uid.as_deref().and_then(|u| semantic.field_by_uid(u, p.field_kind)).map(|f| f.name.as_str());
    zsql_spec::spec::derived_alias(p, name)
}

fn topo_order_calcs(query: &Query, semantic: &SemanticModel) -> Vec<usize> {
    let calc_indices: Vec<usize> = query.projections.iter().enumerate().filter(|(_, p)| p.is_calculation()).map(|(i, _)| i).collect();
    let n = calc_indices.len();
    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ci, &pi) in calc_indices.iter().enumerate() {
        let p = &query.projections[pi];
        for r in &p.projection_refs {
            let want = r.trim().to_lowercase();
            // Match a field projection first (not a calc dependency).
            let is_field_peer = query
                .projections
                .iter()
                .any(|q| !q.is_calculation() && display_alias(semantic, q).trim().to_lowercase() == want);
            if is_field_peer {
                continue;
            }
            if let Some(cj) = calc_indices.iter().position(|&pj| {
                pj != pi && query.projections[pj].alias.as_deref().map(|a| a.trim().to_lowercase()) == Some(want.clone())
            }) {
                if !deps[ci].contains(&cj) {
                    deps[ci].push(cj);
                }
            }
        }
    }
    let mut visited = vec![false; n];
    let mut order = Vec::with_capacity(n);
    fn visit(u: usize, deps: &[Vec<usize>], visited: &mut [bool], order: &mut Vec<usize>) {
        if visited[u] {
            return;
        }
        visited[u] = true;
        for &v in &deps[u] {
            visit(v, deps, visited, order);
        }
        order.push(u);
    }
    for i in 0..n {
        visit(i, &deps, &mut visited, &mut order);
    }
    order.into_iter().map(|ci| calc_indices[ci]).collect()
}

// -------------------------------------------------- reference classification

#[derive(Debug, Clone)]
enum RefTarget<'a> {
    Measure { field: &'a Field, raw_ref: String, alias_ref: Option<String>, peer_idx: Option<usize> },
    Dimension { field: &'a Field, raw_ref: String },
    DimCalc { peer_idx: usize },
}

fn resolve_bracket_ref<'a>(
    name: &str,
    tag: RefTag,
    raw_ref: &str,
    calc: &Projection,
    query: &Query,
    semantic: &'a SemanticModel,
    outer_alias: &str,
) -> Result<RefTarget<'a>> {
    match tag {
        RefTag::Measure => {
            let f = semantic
                .field_by_name(name, FieldKind::Measure)
                .ok_or_else(|| Error::Resolution(format!("Calculation \"{outer_alias}\" references unknown measure [{name}]@m.")))?;
            Ok(RefTarget::Measure { field: f, raw_ref: raw_ref.to_string(), alias_ref: None, peer_idx: None })
        }
        RefTag::Dimension => {
            let f = semantic
                .field_by_name(name, FieldKind::Dimension)
                .ok_or_else(|| Error::Resolution(format!("Calculation \"{outer_alias}\" references unknown dimension [{name}]@d.")))?;
            Ok(RefTarget::Dimension { field: f, raw_ref: raw_ref.to_string() })
        }
        RefTag::Untyped => {
            let want = name.trim().to_lowercase();
            // Check projection_refs first (peer projection alias).
            if calc.projection_refs.iter().any(|r| r.trim().to_lowercase() == want) {
                if let Some((peer_idx, peer)) = query
                    .projections
                    .iter()
                    .enumerate()
                    .find(|(_, q)| q.reference != calc.reference && display_alias(semantic, q).trim().to_lowercase() == want)
                {
                    if peer.is_calculation() {
                        match peer.calc_kind {
                            Some(CalcKind::Dimension) => return Ok(RefTarget::DimCalc { peer_idx }),
                            _ => {
                                let peer_name = display_alias(semantic, peer);
                                return Err(Error::Resolution(format!(
                                    "Calculation \"{outer_alias}\" aggregates over post-aggregation calculation \"{peer_name}\". Specify an explicit `lod` to re-aggregate a computed calculation."
                                )));
                            }
                        }
                    } else if peer.kind == ProjectionKind::Field {
                        let peer_name = display_alias(semantic, peer);
                        if peer.field_kind == Some(FieldKind::Measure) {
                            if peer.has_lod()
                                || peer
                                    .decorators
                                    .iter()
                                    .any(|d| matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize))
                            {
                                return Err(Error::Resolution(format!(
                                    "Calculation \"{outer_alias}\" cannot aggregate over decorated or LOD projection \"{peer_name}\" (window/contribute/temporalize/lod)."
                                )));
                            }
                            let uid = peer.field_uid.as_deref().unwrap_or("");
                            let f = semantic.field_by_uid(uid, Some(FieldKind::Measure)).ok_or_else(|| {
                                Error::Resolution(format!("Calculation \"{outer_alias}\" references unknown measure projection \"{peer_name}\"."))
                            })?;
                            return Ok(RefTarget::Measure {
                                field: f,
                                raw_ref: raw_ref.to_string(),
                                alias_ref: Some(raw_ref.to_string()),
                                peer_idx: Some(peer_idx),
                            });
                        } else if peer.field_kind == Some(FieldKind::Dimension) {
                            if !peer.decorators.is_empty() {
                                return Err(Error::Resolution(format!(
                                    "Calculation \"{outer_alias}\" aggregates over decorated dimension projection \"{peer_name}\". Reference the raw dimension field instead."
                                )));
                            }
                            let uid = peer.field_uid.as_deref().unwrap_or("");
                            let f = semantic.field_by_uid(uid, Some(FieldKind::Dimension)).ok_or_else(|| {
                                Error::Resolution(format!("Calculation \"{outer_alias}\" references unknown dimension projection \"{peer_name}\"."))
                            })?;
                            return Ok(RefTarget::Dimension { field: f, raw_ref: raw_ref.to_string() });
                        }
                    }
                }
            }
            // Otherwise match against calc's resolved measure_refs / dimension_refs.
            if let Some(f) = calc
                .measure_refs
                .iter()
                .filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Measure)))
                .find(|f| f.name.trim().eq_ignore_ascii_case(name.trim()))
            {
                return Ok(RefTarget::Measure { field: f, raw_ref: raw_ref.to_string(), alias_ref: None, peer_idx: None });
            }
            if let Some(f) = calc
                .dimension_refs
                .iter()
                .filter_map(|u| semantic.field_by_uid(u, Some(FieldKind::Dimension)))
                .find(|f| f.name.trim().eq_ignore_ascii_case(name.trim()))
            {
                return Ok(RefTarget::Dimension { field: f, raw_ref: raw_ref.to_string() });
            }
            // Fallback to direct semantic lookup (e.g. inside inlined Dimension calc).
            if let Some(f) = semantic.field_by_name(name, FieldKind::Dimension) {
                return Ok(RefTarget::Dimension { field: f, raw_ref: raw_ref.to_string() });
            }
            if let Some(f) = semantic.field_by_name(name, FieldKind::Measure) {
                return Ok(RefTarget::Measure { field: f, raw_ref: raw_ref.to_string(), alias_ref: None, peer_idx: None });
            }
            Err(Error::Resolution(format!("Calculation \"{outer_alias}\" references unknown symbol [{name}].")))
        }
    }
}

/// Recursively inlines any `CalcKind::Dimension` peer alias referenced inside
/// a SQL fragment, returning `(inlined_sql, collected_dim_uids)`.
fn inline_dim_calcs(
    sql: &str,
    calc: &Projection,
    query: &Query,
    semantic: &SemanticModel,
    outer_alias: &str,
    visiting: &mut Vec<usize>,
) -> Result<String> {
    let tokens = tokenize(sql, "\"@exp\"");
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            if *tag == RefTag::Untyped {
                let raw = &sql[tok.start..tok.end];
                if let Ok(RefTarget::DimCalc { peer_idx }) =
                    resolve_bracket_ref(name, *tag, raw, calc, query, semantic, outer_alias)
                {
                    if visiting.contains(&peer_idx) {
                        return Err(Error::Resolution(format!(
                            "Calculation \"{outer_alias}\" has a circular dimension calculation reference."
                        )));
                    }
                    let peer = &query.projections[peer_idx];
                    let peer_sql = peer.sql.as_deref().unwrap_or_default();
                    visiting.push(peer_idx);
                    let expanded = inline_dim_calcs(peer_sql, peer, query, semantic, outer_alias, visiting)?;
                    visiting.pop();
                    replacements.push((tok.start, tok.end, format!("({expanded})")));
                }
            }
        }
    }
    if replacements.is_empty() {
        return Ok(sql.to_string());
    }
    Ok(splice(sql, &replacements))
}

fn splice(sql: &str, replacements: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (s, e, rep) in replacements {
        if *s >= cursor {
            out.push_str(&sql[cursor..*s]);
            out.push_str(rep);
            cursor = *e;
        }
    }
    out.push_str(&sql[cursor..]);
    out
}

// --------------------------------------------------- per-calc decomposition

#[derive(Debug, Clone)]
struct PeerSlice {
    filters: Vec<zsql_spec::Filter>,
    filter_tree: Option<zsql_spec::Tree>,
    override_filters: bool,
}

enum SpanOutcome {
    Inline {
        sql: String,
    },
    Synthetic {
        field_uid: String,
        field_name: String,
        peer_slice: Option<PeerSlice>,
        extra_where: Option<ExtraWhere>,
    },
}

fn is_whole_span(sql: &str, span: &AggregateSpan) -> bool {
    let bytes = sql.as_bytes();
    let mut lo = 0usize;
    let mut hi = bytes.len();
    loop {
        while lo < hi && bytes[lo].is_ascii_whitespace() {
            lo += 1;
        }
        while hi > lo && bytes[hi - 1].is_ascii_whitespace() {
            hi -= 1;
        }
        if lo == span.start && hi == span.end {
            return true;
        }
        if hi > lo + 1 && bytes[lo] == b'(' && bytes[hi - 1] == b')' {
            // Confirm these outer parens match each other.
            let mut depth = 0i32;
            let mut matched = true;
            for &b in &bytes[lo..hi - 1] {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        matched = false;
                        break;
                    }
                }
            }
            if matched && depth == 1 {
                lo += 1;
                hi -= 1;
                continue;
            }
        }
        return false;
    }
}

fn decompose_calc(state: &mut State<'_>, query: &mut Query, idx: usize) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "decimal".into());

    let (spans, windowed) = analyze_aggregates(&raw_sql, state.agg_refs, "\"@exp\"");
    if spans.is_empty() {
        return Ok(());
    }
    let whole_calc = spans.len() == 1 && !windowed && is_whole_span(&raw_sql, &spans[0]);

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut whole_synthetic: Option<(String, Option<PeerSlice>, Option<ExtraWhere>)> = None;

    for (si, span) in spans.iter().enumerate() {
        let label = if whole_calc { alias.clone() } else { format!("{alias}_agg{}", si + 1) };
        let span_dt = if whole_calc { data_type.as_str() } else { "decimal" };
        let outcome = decompose_span(state, query, &calc, &alias, &raw_sql, span, &label, span_dt)?;
        match outcome {
            SpanOutcome::Synthetic { field_uid, field_name, peer_slice, extra_where } => {
                if whole_calc {
                    whole_synthetic = Some((field_uid, peer_slice, extra_where));
                } else if peer_slice.is_some() || extra_where.is_some() {
                    state.hidden_seq += 1;
                    let helper_alias = format!("__syn_{}_{}", alias, state.hidden_seq);
                    let helper_ref = format!("__synref_{}", state.hidden_seq);
                    let next_ord = query.projections.iter().filter_map(|p| p.ordinal).max().map(|m| m + 1).unwrap_or(0);
                    let (filters, filter_tree, override_filters) = match peer_slice {
                        Some(ps) => (ps.filters, ps.filter_tree, ps.override_filters),
                        None => (vec![], None, false),
                    };
                    let helper = Projection {
                        reference: helper_ref.clone(),
                        kind: ProjectionKind::Field,
                        field_uid: Some(field_uid),
                        field_kind: Some(FieldKind::Measure),
                        alias: Some(helper_alias.clone()),
                        ordinal: Some(next_ord),
                        order_by: None,
                        decorators: vec![],
                        axis: String::new(),
                        is_static: false,
                        sql: None,
                        dimension_refs: vec![],
                        measure_refs: vec![],
                        projection_refs: vec![],
                        calculation_data_type: None,
                        calc_kind: None,
                        filters,
                        filter_tree,
                        override_filters,
                        lod: None,
                        parent: None,
                        source_ref: None,
                        hidden: true,
                        format: None,
                        display_type: None,
                    };
                    if let Some(ew) = extra_where {
                        state.projection_extra_wheres.push((helper_ref.clone(), ew));
                    }
                    state.internal_refs.push(helper_ref);
                    query.projections.push(helper);
                    replacements.push((span.start, span.end, format!("[{helper_alias}]")));
                } else {
                    replacements.push((span.start, span.end, format!("[{field_name}]@m")));
                }
            }
            SpanOutcome::Inline { sql } => {
                replacements.push((span.start, span.end, sql));
            }
        }
    }

    if let Some((uid, peer_slice, extra_where)) = whole_synthetic {
        if let Some(ps) = peer_slice {
            let merged = merge_spec_slice(ps, &query.projections[idx], &alias)?;
            let p = &mut query.projections[idx];
            p.filters = merged.filters;
            p.filter_tree = merged.filter_tree;
            p.override_filters = merged.override_filters;
        }
        if let Some(ew) = extra_where {
            state.projection_extra_wheres.push((query.projections[idx].reference.clone(), ew));
        }
        let p = &mut query.projections[idx];
        p.kind = ProjectionKind::Field;
        p.field_uid = Some(uid);
        p.field_kind = Some(FieldKind::Measure);
        p.sql = None;
        p.calc_kind = None;
        p.dimension_refs = vec![];
        p.measure_refs = vec![];
        p.projection_refs = vec![];
        state.changed = true;
        return Ok(());
    }

    // Rewrite outer formula and recompute its references, turning the calc into PostAgg.
    let new_sql = splice(&raw_sql, &replacements);
    let (new_m, new_d, new_p) = recompute_postagg_refs(&new_sql, &calc, query, state.semantic, &state.fields);
    let p = &mut query.projections[idx];
    p.sql = Some(new_sql);
    p.calc_kind = Some(CalcKind::PostAgg);
    p.measure_refs = new_m;
    p.dimension_refs = new_d;
    p.projection_refs = new_p;
    state.changed = true;
    Ok(())
}

fn recompute_postagg_refs(
    sql: &str,
    orig_calc: &Projection,
    query: &Query,
    semantic: &SemanticModel,
    syn_fields: &[Field],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let tokens = tokenize(sql, "\"@exp\"");
    let mut measure_refs = Vec::new();
    let mut dimension_refs = Vec::new();
    let mut projection_refs = Vec::new();
    let push_uniq = |v: &mut Vec<String>, s: String| {
        if !v.contains(&s) {
            v.push(s);
        }
    };
    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            match tag {
                RefTag::Measure => {
                    if let Some(f) = syn_fields.iter().find(|f| f.name.eq_ignore_ascii_case(name)) {
                        push_uniq(&mut measure_refs, f.uid.clone());
                    } else if let Some(f) = semantic.field_by_name(name, FieldKind::Measure) {
                        push_uniq(&mut measure_refs, f.uid.clone());
                    }
                }
                RefTag::Dimension => {
                    if let Some(f) = semantic.field_by_name(name, FieldKind::Dimension) {
                        push_uniq(&mut dimension_refs, f.uid.clone());
                    }
                }
                RefTag::Untyped => {
                    let want = name.trim().to_lowercase();
                    if orig_calc.projection_refs.iter().any(|r| r.trim().to_lowercase() == want)
                        || query.projections.iter().any(|q| {
                            q.reference != orig_calc.reference && display_alias(semantic, q).trim().to_lowercase() == want
                        })
                    {
                        push_uniq(&mut projection_refs, want);
                    } else if let Some(f) = semantic.field_by_name(name, FieldKind::Measure) {
                        push_uniq(&mut measure_refs, f.uid.clone());
                    } else if let Some(f) = semantic.field_by_name(name, FieldKind::Dimension) {
                        push_uniq(&mut dimension_refs, f.uid.clone());
                    }
                }
            }
        }
    }
    (measure_refs, dimension_refs, projection_refs)
}

// --------------------------------------------------- per-span decomposition

#[allow(clippy::too_many_arguments)]
fn decompose_span(
    state: &mut State<'_>,
    query: &Query,
    calc: &Projection,
    alias: &str,
    full_sql: &str,
    span: &AggregateSpan,
    label: &str,
    data_type: &str,
) -> Result<SpanOutcome> {
    // First inline any Dimension calc aliases inside this span's text.
    let raw_call = &full_sql[span.start..span.end];
    let inlined_call = inline_dim_calcs(raw_call, calc, query, state.semantic, alias, &mut vec![])?;
    // Re-analyze the inlined call so offsets match `inlined_call`.
    let (inner_spans, _) = analyze_aggregates(&inlined_call, state.agg_refs, "\"@exp\"");
    let eff_span = inner_spans.first().cloned().unwrap_or_else(|| AggregateSpan {
        func: span.func.clone(),
        start: 0,
        end: inlined_call.len(),
        args_start: span.args_start.saturating_sub(span.start),
        args_end: span.args_end.saturating_sub(span.start).min(inlined_call.len()),
        filter_start: span.filter_start.map(|x| x.saturating_sub(span.start)),
        filter_end: span.filter_end.map(|x| x.saturating_sub(span.start)),
        distinct: span.distinct,
        measures: span.measures.clone(),
        dimensions: span.dimensions.clone(),
        aliases: span.aliases.clone(),
    });

    // Classify every bracket ref inside `inlined_call`.
    let call_tokens = tokenize(&inlined_call, "\"@exp\"");
    let mut measures: Vec<(&Field, String, Option<String>, Option<usize>)> = Vec::new(); // (field, raw_ref, alias_ref, peer_idx)
    let mut dims: Vec<(&Field, String)> = Vec::new();
    for tok in &call_tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            let raw = &inlined_call[tok.start..tok.end];
            match resolve_bracket_ref(name, *tag, raw, calc, query, state.semantic, alias)? {
                RefTarget::Measure { field, raw_ref, alias_ref, peer_idx } => {
                    if !measures.iter().any(|(f, _, ar, pi)| f.id == field.id && *ar == alias_ref && *pi == peer_idx) {
                        measures.push((field, raw_ref, alias_ref, peer_idx));
                    }
                }
                RefTarget::Dimension { field, raw_ref } => {
                    if !dims.iter().any(|(f, _)| f.id == field.id) {
                        dims.push((field, raw_ref));
                    }
                }
                RefTarget::DimCalc { .. } => unreachable!("Dimension calcs were inlined"),
            }
        }
    }

    // ---- Rule A: Pure-dimension or zero-field aggregate (no measures) ----
    if measures.is_empty() {
        return lift_dim_or_zero_field(state, query, alias, &inlined_call, &eff_span, &dims, label, data_type);
    }

    // ---- Rule B: Identity shortcut (`sum([M])`, `avg([Avg])`, `min([Min])`, `max([Max])`) ----
    if eff_span.filter_start.is_none() && !eff_span.distinct && dims.is_empty() && measures.len() == 1 {
        if let Some(ref_text) = single_ref_arg(&inlined_call, &eff_span) {
            let (m_field, _, alias_ref, _) = &measures[0];
            if is_identity_shortcut(state, &eff_span.func, m_field) {
                let replacement = alias_ref.clone().unwrap_or_else(|| ref_text);
                return Ok(SpanOutcome::Inline { sql: replacement });
            }
        }
    }

    // ---- Rule C: Linear `sum` distribution (`sum(c1 * [A] ± c2 * [B] ± c)`) ----
    if eff_span.func == "sum" && !eff_span.distinct && eff_span.filter_start.is_none() && dims.is_empty() {
        let arg_sql = &inlined_call[eff_span.args_start..eff_span.args_end];
        if let Some(lin) = parse_linear_expr(arg_sql, calc, query, state.semantic, alias)? {
            // Verify every measure term is sum/count-distributable.
            let all_distributable = lin.terms.iter().all(|(_, m, _, _)| is_sum_distributable(state, m));
            let any_filtered_peer = lin.terms.iter().any(|(_, _, _, pi)| {
                pi.is_some_and(|i| !query.projections[i].filters.is_empty() || query.projections[i].override_filters)
            });
            if all_distributable
                && !(any_filtered_peer && lin.constant.abs() > 1e-12)
                && (lin.terms.len() >= 2
                    || (lin.terms.len() == 1 && (lin.constant != 0.0 || (lin.terms[0].0 - 1.0).abs() > f64::EPSILON)))
            {
                return compile_linear_sum(state, alias, label, lin);
            }
        }
    }

    // Extract consistent filtered peer slice (e.g. `avg([US Revenue])`), refusing mixed slices in one call.
    let peer_slice = extract_peer_slice(&measures, query, alias, &eff_span.func)?;

    // ---- Rule D: Pure Structure Default Grain (Rules 4a–4d) ----
    let normalized_sql = normalize_filter_to_case(&inlined_call, &eff_span);
    let force_row = matches!(calc.lod.as_ref().map(|l| &l.kind), Some(LodKind::Row));
    let structure = if force_row {
        let conditional_sum = eff_span.func == "sum"
            && !eff_span.distinct
            && (eff_span.filter_start.is_some()
                || call_tokens.iter().any(|t| matches!(&t.kind, TokenKind::Word(w) if w == "case" || w == "if" || w == "iif")));
        CallStructure::RowGrain { conditional_sum }
    } else {
        classify_call_structure(&inlined_call, &eff_span, calc, query, state.semantic, alias)?
    };

    match structure {
        CallStructure::RowGrain { conditional_sum } => {
            state.inferred_lods.push(InferredLod { calculation: alias.to_string(), inferred_lod: json!("row") });
            pushdown_row_grain(
                state,
                calc,
                query,
                alias,
                &inlined_call,
                &normalized_sql,
                &eff_span,
                &measures,
                &dims,
                conditional_sum,
                peer_slice,
                label,
                data_type,
            )
        }
        CallStructure::AutoInclude { entity_dims, extra_where, outer_sql } => {
            let dim_names: Vec<String> = entity_dims.iter().map(|f| f.name.clone()).collect();
            state.inferred_lods.push(InferredLod {
                calculation: alias.to_string(),
                inferred_lod: json!({ "include": dim_names }),
            });
            register_auto_include(
                state,
                query,
                alias,
                label,
                data_type,
                &entity_dims,
                &measures,
                extra_where,
                peer_slice,
                outer_sql,
            )
        }
        CallStructure::RefuseMixedPredicates { cond_dims } => Err(Error::Resolution(format!(
            "Calculation \"{alias}\" mixes condition-only dimension(s) ({}) with a measure predicate across OR or multiple WHEN branches inside `{}(...)`. Specify an explicit `lod` (`\"row\"` or `{{\"include\": [...]}}`) or separate filtered calculations.",
            cond_dims.join(", "),
            eff_span.func
        ))),
    }
}

// ------------------------------------------------ Rule A: pure-dim / 0-field

#[allow(clippy::too_many_arguments)]
fn lift_dim_or_zero_field(
    state: &mut State<'_>,
    query: &Query,
    alias: &str,
    inlined_call: &str,
    span: &AggregateSpan,
    dims: &[(&Field, String)],
    label: &str,
    data_type: &str,
) -> Result<SpanOutcome> {
    let normalized = normalize_filter_to_case(inlined_call, span);
    // Rewrite any untyped dim alias refs inside `normalized` to `[Field Name]@d`.
    let expr_sql = canonicalize_dim_refs(&normalized, dims);
    let dim_ids: Vec<Id> = dims.iter().map(|(f, _)| f.id).collect();

    let tables: Vec<&zsql_semantic::Table> = if dims.is_empty() {
        // Zero-field aggregate (`count(*)`, `sum(1)`): host unambiguously on the query's fact universe.
        pick_zero_field_hosts(state, query, alias, inlined_call)?
    } else {
        let ts: Vec<_> = state
            .universes
            .bases
            .iter()
            .filter(|b| dim_ids.iter().all(|did| b.has_dimension(*did)))
            .map(|b| b.root)
            .collect();
        if ts.is_empty() {
            let names: Vec<&str> = dims.iter().map(|(d, _)| d.name.as_str()).collect();
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" aggregates {}, which no table reaches together, so it cannot be computed.",
                names.join(", ")
            )));
        }
        ts
    };

    let per_table = tables.into_iter().map(|t| (t, expr_sql.clone(), vec![], dim_ids.clone())).collect();
    let (_, uid, name) = state.register_synthetic(label, data_type, per_table);
    Ok(SpanOutcome::Synthetic { field_uid: uid, field_name: name, peer_slice: None, extra_where: None })
}

fn pick_zero_field_hosts<'a>(
    state: &State<'a>,
    query: &Query,
    alias: &str,
    call_sql: &str,
) -> Result<Vec<&'a zsql_semantic::Table>> {
    // Query-level dimensions (projected dims + dim filters).
    let mut q_dim_ids: Vec<Id> = Vec::new();
    for p in &query.projections {
        if !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension) {
            if let Some(f) = p.field_uid.as_deref().and_then(|u| state.semantic.field_by_uid(u, Some(FieldKind::Dimension))) {
                if !q_dim_ids.contains(&f.id) {
                    q_dim_ids.push(f.id);
                }
            }
        } else if p.is_calculation() && p.calc_kind == Some(CalcKind::Dimension) {
            for u in &p.dimension_refs {
                if let Some(f) = state.semantic.field_by_uid(u, Some(FieldKind::Dimension)) {
                    if !q_dim_ids.contains(&f.id) {
                        q_dim_ids.push(f.id);
                    }
                }
            }
        }
    }
    for f in &query.filters {
        if f.field_kind == Some(FieldKind::Dimension) {
            if let Some(fld) = state.semantic.field_by_uid(&f.field_uid, Some(FieldKind::Dimension)) {
                if !q_dim_ids.contains(&fld.id) {
                    q_dim_ids.push(fld.id);
                }
            }
        }
    }

    // Model measures in the query.
    let mut q_msr_ids: Vec<Id> = Vec::new();
    for p in &query.projections {
        if !p.is_calculation() && p.field_kind == Some(FieldKind::Measure) {
            if let Some(u) = p.field_uid.as_deref() {
                if !u.starts_with(SYNTHETIC_MEASURE) {
                    if let Some(f) = state.semantic.field_by_uid(u, Some(FieldKind::Measure)) {
                        if !q_msr_ids.contains(&f.id) {
                            q_msr_ids.push(f.id);
                        }
                    }
                }
            }
        }
        for u in &p.measure_refs {
            if !u.starts_with(SYNTHETIC_MEASURE) {
                if let Some(f) = state.semantic.field_by_uid(u, Some(FieldKind::Measure)) {
                    if !q_msr_ids.contains(&f.id) {
                        q_msr_ids.push(f.id);
                    }
                }
            }
        }
    }
    for f in &query.filters {
        if f.field_kind == Some(FieldKind::Measure) {
            if let Some(fld) = state.semantic.field_by_uid(&f.field_uid, Some(FieldKind::Measure)) {
                if !q_msr_ids.contains(&fld.id) {
                    q_msr_ids.push(fld.id);
                }
            }
        }
    }

    let mut candidates: Vec<_> =
        state.universes.bases.iter().filter(|b| q_dim_ids.iter().all(|d| b.has_dimension(*d))).collect();
    if candidates.is_empty() {
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" contains `{call_sql}`, but no table reaches all dimensions of the query."
        )));
    }

    // Explicit `hints` narrow candidate tables.
    if !query.hints.is_empty() {
        let hinted: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|b| {
                query
                    .hints
                    .iter()
                    .any(|h| b.root.uid.eq_ignore_ascii_case(h) || b.root.name.eq_ignore_ascii_case(h))
            })
            .collect();
        if !hinted.is_empty() {
            return Ok(hinted.into_iter().map(|b| b.root).collect());
        }
    }

    // If the query has model measures, check whether one universe holds all of them.
    if !q_msr_ids.is_empty() {
        let holding_all: Vec<_> =
            candidates.iter().copied().filter(|b| q_msr_ids.iter().all(|m| b.has_measure(*m))).collect();
        if !holding_all.is_empty() {
            return Ok(holding_all.into_iter().map(|b| b.root).collect());
        }
        let holding_any: Vec<&str> = candidates
            .iter()
            .filter(|b| q_msr_ids.iter().any(|m| b.has_measure(*m)))
            .map(|b| b.root.name.as_str())
            .collect();
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" contains `{call_sql}`, which has no field references, and the query spans multiple fact tables ({}). Add `hints` to specify which table to aggregate on.",
            holding_any.join(", ")
        )));
    }

    // No model measures and no hints: unambiguous only if a single table qualifies.
    if candidates.len() == 1 {
        return Ok(vec![candidates[0].root]);
    }
    candidates.sort_by(|a, b| a.root.name.cmp(&b.root.name));
    let names: Vec<&str> = candidates.iter().map(|b| b.root.name.as_str()).collect();
    Err(Error::Resolution(format!(
        "Calculation \"{alias}\" contains `{call_sql}`, which has no field references, and multiple tables ({}) can answer this query. Add `hints` or a field from the intended table.",
        names.join(", ")
    )))
}

// ------------------------------------------------ Rule B: identity shortcuts

fn single_ref_arg(sql: &str, span: &AggregateSpan) -> Option<String> {
    let arg = &sql[span.args_start..span.args_end];
    let tokens = tokenize(arg, "\"@exp\"");
    let mut lo = 0usize;
    let mut hi = tokens.len();
    while hi > lo + 2 && matches!(tokens[lo].kind, TokenKind::LParen) && matches!(tokens[hi - 1].kind, TokenKind::RParen) {
        let mut depth = 0i32;
        let mut ok = true;
        for t in &tokens[lo..hi - 1] {
            match t.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        ok = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if ok && depth == 1 {
            lo += 1;
            hi -= 1;
        } else {
            break;
        }
    }
    if hi == lo + 1 {
        if let TokenKind::BracketRef { .. } = &tokens[lo].kind {
            return Some(arg[tokens[lo].start..tokens[lo].end].to_string());
        }
    }
    None
}

fn measure_simple_aggregates(state: &State<'_>, field: &Field) -> Vec<Option<SimpleAggregate>> {
    let mut out = Vec::new();
    for exp in state.semantic.snapshot().expressions.iter().filter(|e| e.field_id == field.id) {
        if !exp.measure_ref_ids.is_empty() {
            out.push(None);
            continue;
        }
        let quote = state
            .semantic
            .table(exp.table_id)
            .map(|t| state.quote_for_table(t))
            .unwrap_or_else(|| "\"@exp\"".to_string());
        let parsed = exp.sql.as_deref().and_then(|s| unwrap_simple_aggregate(s, &quote));
        out.push(parsed);
    }
    out
}

fn is_identity_shortcut(state: &State<'_>, outer_func: &str, field: &Field) -> bool {
    let aggs = measure_simple_aggregates(state, field);
    if aggs.is_empty() {
        return false;
    }
    match outer_func {
        "sum" => aggs.iter().all(|a| matches!(a, Some(sa) if sa.func == "sum" || sa.func == "count")),
        "avg" => aggs.iter().all(|a| matches!(a, Some(sa) if sa.func == "avg" && !sa.distinct)),
        "min" => aggs.iter().all(|a| matches!(a, Some(sa) if sa.func == "min")),
        "max" => aggs.iter().all(|a| matches!(a, Some(sa) if sa.func == "max")),
        _ => false,
    }
}

fn is_sum_distributable(state: &State<'_>, field: &Field) -> bool {
    is_identity_shortcut(state, "sum", field)
}

// ------------------------------------------------ Rule C: linear sum

struct LinearExpr<'a> {
    /// `(coefficient, field, original_ref_text, peer_idx)`
    terms: Vec<(f64, &'a Field, String, Option<usize>)>,
    constant: f64,
}

fn parse_linear_expr<'a>(
    sql: &str,
    calc: &Projection,
    query: &Query,
    semantic: &'a SemanticModel,
    alias: &str,
) -> Result<Option<LinearExpr<'a>>> {
    let tokens = tokenize(sql, "\"@exp\"");
    if tokens.is_empty() {
        return Ok(None);
    }
    struct Parser<'t, 'a> {
        sql: &'t str,
        tokens: &'t [Token],
        pos: usize,
        calc: &'t Projection,
        query: &'t Query,
        semantic: &'a SemanticModel,
        alias: &'t str,
    }
    impl<'t, 'a> Parser<'t, 'a> {
        fn peek(&self) -> Option<&Token> {
            self.tokens.get(self.pos)
        }
        fn parse_expr(&mut self) -> Result<Option<LinearExpr<'a>>> {
            let Some(mut acc) = self.parse_term()? else { return Ok(None) };
            while let Some(tok) = self.peek() {
                let sign = match &tok.kind {
                    TokenKind::Op(op) if op == "+" => 1.0,
                    TokenKind::Op(op) if op == "-" => -1.0,
                    _ => break,
                };
                self.pos += 1;
                let Some(rhs) = self.parse_term()? else { return Ok(None) };
                for (c, f, r, pi) in rhs.terms {
                    acc.terms.push((sign * c, f, r, pi));
                }
                acc.constant += sign * rhs.constant;
            }
            Ok(Some(acc))
        }
        fn parse_term(&mut self) -> Result<Option<LinearExpr<'a>>> {
            let Some(mut acc) = self.parse_unary()? else { return Ok(None) };
            while let Some(tok) = self.peek() {
                let is_mul = matches!(tok.kind, TokenKind::Star);
                let is_div = matches!(&tok.kind, TokenKind::Op(op) if op == "/");
                if !is_mul && !is_div {
                    break;
                }
                self.pos += 1;
                let Some(rhs) = self.parse_unary()? else { return Ok(None) };
                if is_mul {
                    if acc.terms.is_empty() {
                        let k = acc.constant;
                        acc = LinearExpr {
                            terms: rhs.terms.into_iter().map(|(c, f, r, pi)| (k * c, f, r, pi)).collect(),
                            constant: k * rhs.constant,
                        };
                    } else if rhs.terms.is_empty() {
                        let k = rhs.constant;
                        for (c, _, _, _) in &mut acc.terms {
                            *c *= k;
                        }
                        acc.constant *= k;
                    } else {
                        // Measure * Measure -> non-linear.
                        return Ok(None);
                    }
                } else {
                    if !rhs.terms.is_empty() || rhs.constant == 0.0 {
                        return Ok(None);
                    }
                    let k = rhs.constant;
                    for (c, _, _, _) in &mut acc.terms {
                        *c /= k;
                    }
                    acc.constant /= k;
                }
            }
            Ok(Some(acc))
        }
        fn parse_unary(&mut self) -> Result<Option<LinearExpr<'a>>> {
            if let Some(Token { kind: TokenKind::Op(op), .. }) = self.peek() {
                if op == "+" {
                    self.pos += 1;
                    return self.parse_unary();
                }
                if op == "-" {
                    self.pos += 1;
                    let Some(mut inner) = self.parse_unary()? else { return Ok(None) };
                    for (c, _, _, _) in &mut inner.terms {
                        *c = -*c;
                    }
                    inner.constant = -inner.constant;
                    return Ok(Some(inner));
                }
            }
            self.parse_primary()
        }
        fn parse_primary(&mut self) -> Result<Option<LinearExpr<'a>>> {
            let Some(tok) = self.peek().cloned() else { return Ok(None) };
            match &tok.kind {
                TokenKind::LParen => {
                    self.pos += 1;
                    let Some(inner) = self.parse_expr()? else { return Ok(None) };
                    if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::RParen)) {
                        return Ok(None);
                    }
                    self.pos += 1;
                    Ok(Some(inner))
                }
                TokenKind::Number => {
                    self.pos += 1;
                    let Ok(v) = self.sql[tok.start..tok.end].parse::<f64>() else { return Ok(None) };
                    Ok(Some(LinearExpr { terms: vec![], constant: v }))
                }
                TokenKind::BracketRef { name, tag } => {
                    self.pos += 1;
                    let raw = &self.sql[tok.start..tok.end];
                    match resolve_bracket_ref(name, *tag, raw, self.calc, self.query, self.semantic, self.alias)? {
                        RefTarget::Measure { field, raw_ref, alias_ref, peer_idx } => {
                            let use_ref = alias_ref.unwrap_or(raw_ref);
                            Ok(Some(LinearExpr { terms: vec![(1.0, field, use_ref, peer_idx)], constant: 0.0 }))
                        }
                        _ => Ok(None),
                    }
                }
                _ => Ok(None),
            }
        }
    }

    let mut p = Parser { sql, tokens: &tokens, pos: 0, calc, query, semantic, alias };
    let Some(res) = p.parse_expr()? else { return Ok(None) };
    if p.pos != tokens.len() || res.terms.is_empty() {
        return Ok(None);
    }
    Ok(Some(res))
}

fn format_coeff(c: f64) -> String {
    if (c.fract()).abs() < 1e-12 {
        format!("{}", c as i64)
    } else {
        format!("{c}")
    }
}

fn compile_linear_sum(state: &mut State<'_>, alias: &str, label: &str, lin: LinearExpr<'_>) -> Result<SpanOutcome> {
    // Combine duplicate references to the exact same measure & ref text
    // (keep `[US Revenue]` and `[EU Revenue]` separate even when they share a field!).
    let mut terms: Vec<(f64, &Field, String)> = Vec::new();
    for (c, f, r, _) in lin.terms {
        if let Some((ec, _, _)) = terms.iter_mut().find(|(_, ef, er)| ef.id == f.id && er.eq_ignore_ascii_case(&r)) {
            *ec += c;
        } else {
            terms.push((c, f, r));
        }
    }
    terms.retain(|(c, _, _)| c.abs() > 1e-12);

    // Optional additive constant `c` -> `c * count(*)` on a common host table.
    let mut all_terms: Vec<(f64, String)> = terms.iter().map(|(c, _, r)| (*c, r.clone())).collect();
    if lin.constant.abs() > 1e-12 {
        let common_tables: Vec<_> = state
            .universes
            .bases
            .iter()
            .filter(|b| terms.iter().all(|(_, f, _)| state.semantic.expression_for(b.root.id, f.id).is_some()))
            .map(|b| b.root)
            .collect();
        if common_tables.is_empty() {
            let names: Vec<&str> = terms.iter().map(|(_, f, _)| f.name.as_str()).collect();
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" distributes an additive constant inside `sum(...)` across measures from different tables ({}). Specify an explicit `lod` or split the constant into a separate expression.",
                names.join(", ")
            )));
        }
        let per_table = common_tables.into_iter().map(|t| (t, "count(*)".to_string(), vec![], vec![])).collect();
        let (_, _, count_name) = state.register_synthetic(&format!("{label}_cnt"), "bigint", per_table);
        all_terms.push((lin.constant, format!("[{count_name}]@m")));
    }

    if all_terms.is_empty() {
        if let Some((_, f, _)) = terms.first() {
            return Ok(SpanOutcome::Inline {
                sql: format!("(CASE WHEN [{}]@m IS NULL THEN NULL ELSE 0 END)", f.name),
            });
        }
        return Ok(SpanOutcome::Inline { sql: "0".to_string() });
    }
    if all_terms.len() == 1 {
        let (c, r) = &all_terms[0];
        let sql = if (*c - 1.0).abs() < 1e-12 {
            r.clone()
        } else if (*c + 1.0).abs() < 1e-12 {
            format!("(-{r})")
        } else {
            format!("({} * {r})", format_coeff(*c))
        };
        return Ok(SpanOutcome::Inline { sql });
    }

    let null_checks: Vec<String> = all_terms.iter().map(|(_, r)| format!("{r} IS NULL")).collect();
    let mut sum_expr = String::new();
    for (i, (c, r)) in all_terms.iter().enumerate() {
        let abs_c = c.abs();
        let term = if (abs_c - 1.0).abs() < 1e-12 {
            format!("COALESCE({r}, 0)")
        } else {
            format!("{} * COALESCE({r}, 0)", format_coeff(abs_c))
        };
        if i == 0 {
            if *c < 0.0 {
                sum_expr.push_str(&format!("-{term}"));
            } else {
                sum_expr.push_str(&term);
            }
        } else if *c < 0.0 {
            sum_expr.push_str(&format!(" - {term}"));
        } else {
            sum_expr.push_str(&format!(" + {term}"));
        }
    }
    let sql = format!("CASE WHEN {} THEN NULL ELSE {sum_expr} END", null_checks.join(" AND "));
    Ok(SpanOutcome::Inline { sql })
}

// ------------------------------------------------ Rule D: 4a / 4b / 4c / 4d

enum CallStructure<'a> {
    RowGrain {
        conditional_sum: bool,
    },
    AutoInclude {
        entity_dims: Vec<&'a Field>,
        extra_where: Vec<ExtraWhere>,
        outer_sql: String,
    },
    RefuseMixedPredicates {
        cond_dims: Vec<String>,
    },
}

/// Rewrites `AGG(distinct? target) FILTER (WHERE cond)` into portable
/// `AGG(distinct? CASE WHEN cond THEN target END)` across all dialects.
/// Calls without `FILTER` are returned unchanged.
fn normalize_filter_to_case(call_sql: &str, span: &AggregateSpan) -> String {
    let (Some(fs), Some(fe)) = (span.filter_start, span.filter_end) else {
        return call_sql.to_string();
    };
    let cond = call_sql[fs..fe].trim();
    let raw_arg = call_sql[span.args_start..span.args_end].trim();
    let (distinct_kw, target) = if span.distinct {
        let rest = raw_arg.get(8..).map(str::trim).unwrap_or(raw_arg);
        ("DISTINCT ", rest)
    } else {
        ("", raw_arg)
    };
    let target = if target == "*" { "1" } else { target };
    format!("{}({distinct_kw}CASE WHEN {cond} THEN {target} END)", span.func)
}

fn classify_call_structure<'a>(
    call_sql: &str,
    span: &AggregateSpan,
    calc: &Projection,
    query: &Query,
    semantic: &'a SemanticModel,
    alias: &str,
) -> Result<CallStructure<'a>> {
    let mut pred_measures: Vec<&'a Field> = Vec::new();
    let mut pred_dims: Vec<&'a Field> = Vec::new();
    let mut target_measures: Vec<&'a Field> = Vec::new();
    let mut target_dims: Vec<&'a Field> = Vec::new();
    let mut has_case_or_filter = span.filter_start.is_some();

    let mut classify_tokens = |src: &str, toks: &[Token], in_pred: bool| -> Result<()> {
        for tok in toks {
            if let TokenKind::BracketRef { name, tag } = &tok.kind {
                let raw = &src[tok.start..tok.end];
                match resolve_bracket_ref(name, *tag, raw, calc, query, semantic, alias)? {
                    RefTarget::Measure { field, .. } => {
                        let dst = if in_pred { &mut pred_measures } else { &mut target_measures };
                        if !dst.iter().any(|f| f.id == field.id) {
                            dst.push(field);
                        }
                    }
                    RefTarget::Dimension { field, .. } => {
                        let dst = if in_pred { &mut pred_dims } else { &mut target_dims };
                        if !dst.iter().any(|f| f.id == field.id) {
                            dst.push(field);
                        }
                    }
                    RefTarget::DimCalc { .. } => {}
                }
            }
        }
        Ok(())
    };

    if let (Some(fs), Some(fe)) = (span.filter_start, span.filter_end) {
        let cond_sql = &call_sql[fs..fe];
        let cond_toks = tokenize(cond_sql, "\"@exp\"");
        classify_tokens(cond_sql, &cond_toks, true)?;

        let arg_sql = &call_sql[span.args_start..span.args_end];
        let arg_toks = tokenize(arg_sql, "\"@exp\"");
        walk_positions(arg_sql, &arg_toks, false, &mut has_case_or_filter, &mut classify_tokens)?;
    } else {
        let arg_sql = &call_sql[span.args_start..span.args_end];
        let arg_toks = tokenize(arg_sql, "\"@exp\"");
        walk_positions(arg_sql, &arg_toks, false, &mut has_case_or_filter, &mut classify_tokens)?;
    }

    // Rule 4a: no measure in predicate position -> row grain.
    if pred_measures.is_empty() {
        let conditional_sum = span.func == "sum" && !span.distinct && has_case_or_filter;
        return Ok(CallStructure::RowGrain { conditional_sum });
    }

    // Rule 4b: measure in predicate, NO entity dim in target -> row grain.
    if target_dims.is_empty() {
        return Ok(CallStructure::RowGrain { conditional_sum: false });
    }

    // Rule 4c vs 4d: measure in predicate WITH entity dim(s) `E = target_dims` in target.
    let cond_only_dims: Vec<&'a Field> =
        pred_dims.iter().copied().filter(|d| !target_dims.iter().any(|e| e.id == d.id)).collect();

    if cond_only_dims.is_empty() {
        let normalized = normalize_filter_to_case(call_sql, span);
        let outer_sql = canonicalize_all_refs(&normalized, calc, query, semantic, alias)?;
        return Ok(CallStructure::AutoInclude { entity_dims: target_dims, extra_where: vec![], outer_sql });
    }

    // Condition-only dims are present alongside measure predicates.
    // Extract top-level pure-dim AND conjuncts if this is a single-branch CASE WHEN or FILTER.
    let Some(single_branch) = extract_single_branch_condition(call_sql, span) else {
        return Ok(CallStructure::RefuseMixedPredicates {
            cond_dims: cond_only_dims.iter().map(|d| d.name.clone()).collect(),
        });
    };

    let conjuncts = split_top_level_and(&single_branch.cond_sql);
    let mut extra_where: Vec<ExtraWhere> = Vec::new();
    let mut kept_conjuncts: Vec<String> = Vec::new();

    for conj in conjuncts {
        let c_toks = tokenize(&conj, "\"@exp\"");
        let mut c_has_measure = false;
        let mut c_cond_dims: Vec<&Field> = Vec::new();
        let mut c_all_dims: Vec<&Field> = Vec::new();
        for tok in &c_toks {
            if let TokenKind::BracketRef { name, tag } = &tok.kind {
                let raw = &conj[tok.start..tok.end];
                match resolve_bracket_ref(name, *tag, raw, calc, query, semantic, alias)? {
                    RefTarget::Measure { .. } => c_has_measure = true,
                    RefTarget::Dimension { field, .. } => {
                        if !c_all_dims.iter().any(|f| f.id == field.id) {
                            c_all_dims.push(field);
                        }
                        if cond_only_dims.iter().any(|cd| cd.id == field.id) && !c_cond_dims.iter().any(|f| f.id == field.id) {
                            c_cond_dims.push(field);
                        }
                    }
                    RefTarget::DimCalc { .. } => {}
                }
            }
        }
        if c_has_measure && !c_cond_dims.is_empty() {
            // Condition-only dim coupled with a measure inside one conjunct (e.g. OR).
            return Ok(CallStructure::RefuseMixedPredicates {
                cond_dims: cond_only_dims.iter().map(|d| d.name.clone()).collect(),
            });
        }
        if !c_has_measure && !c_cond_dims.is_empty() {
            let canon = canonicalize_all_refs(&conj, calc, query, semantic, alias)?;
            extra_where.push(ExtraWhere {
                sql: canon,
                dimension_uids: c_all_dims.iter().map(|d| d.uid.clone()).collect(),
            });
        } else {
            kept_conjuncts.push(conj);
        }
    }

    let kept_cond = kept_conjuncts.join(" AND ");
    let distinct_kw = if span.distinct { "DISTINCT " } else { "" };
    let else_part = match &single_branch.else_sql {
        Some(e) => format!(" ELSE {e}"),
        None => String::new(),
    };
    let rebuilt = format!("{}({distinct_kw}CASE WHEN {kept_cond} THEN {}{else_part} END)", span.func, single_branch.then_sql);
    let outer_sql = canonicalize_all_refs(&rebuilt, calc, query, semantic, alias)?;

    Ok(CallStructure::AutoInclude { entity_dims: target_dims, extra_where, outer_sql })
}

/// Walks tokens marking `CASE ... WHEN <pred> THEN <target> ELSE <target> END`
/// and `IF(<pred>, <then>, <else>)` / `IIF(...)` predicate vs target positions.
fn walk_positions<F>(
    src: &str,
    tokens: &[Token],
    in_pred: bool,
    has_case: &mut bool,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &[Token], bool) -> Result<()>,
{
    let mut i = 0;
    while i < tokens.len() {
        if matches!(&tokens[i].kind, TokenKind::Word(w) if w == "case") {
            *has_case = true;
            // Find matching END for this CASE.
            let end_idx = find_matching_case_end(tokens, i).unwrap_or(tokens.len());
            let mut cur = i + 1;
            let mut cur_in_pred = true; // Between CASE and first WHEN (subject) or after WHEN is predicate.
            let mut seg_start = cur;
            let mut depth_paren = 0i32;
            let mut depth_case = 0i32;
            while cur < end_idx {
                match &tokens[cur].kind {
                    TokenKind::LParen => depth_paren += 1,
                    TokenKind::RParen => depth_paren -= 1,
                    TokenKind::Word(w) if w == "case" => depth_case += 1,
                    TokenKind::Word(w) if w == "end" => depth_case -= 1,
                    TokenKind::Word(w) if depth_paren == 0 && depth_case == 0 && matches!(w.as_str(), "when" | "then" | "else") => {
                        if seg_start < cur {
                            walk_positions(src, &tokens[seg_start..cur], in_pred || cur_in_pred, has_case, visit)?;
                        }
                        cur_in_pred = w == "when";
                        seg_start = cur + 1;
                    }
                    _ => {}
                }
                cur += 1;
            }
            if seg_start < end_idx {
                walk_positions(src, &tokens[seg_start..end_idx], in_pred || cur_in_pred, has_case, visit)?;
            }
            i = (end_idx + 1).min(tokens.len());
            continue;
        }
        if matches!(&tokens[i].kind, TokenKind::Word(w) if w == "if" || w == "iif")
            && matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen))
        {
            *has_case = true;
            if let Some(rp) = matching_rparen_tok(tokens, i + 1) {
                let args = split_top_level_commas(&tokens[i + 2..rp]);
                for (ai, slice) in args.into_iter().enumerate() {
                    walk_positions(src, slice, in_pred || ai == 0, has_case, visit)?;
                }
                i = rp + 1;
                continue;
            }
        }
        visit(src, &tokens[i..i + 1], in_pred)?;
        i += 1;
    }
    Ok(())
}

fn find_matching_case_end(tokens: &[Token], case_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (idx, tok) in tokens.iter().enumerate().skip(case_idx) {
        if let TokenKind::Word(w) = &tok.kind {
            if w == "case" {
                depth += 1;
            } else if w == "end" {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
        }
    }
    None
}

fn matching_rparen_tok(tokens: &[Token], lp: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (idx, tok) in tokens.iter().enumerate().skip(lp) {
        match tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Comma if depth == 0 => {
                out.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&tokens[start..]);
    out
}

struct SingleBranch {
    cond_sql: String,
    then_sql: String,
    else_sql: Option<String>,
}

fn extract_single_branch_condition(call_sql: &str, span: &AggregateSpan) -> Option<SingleBranch> {
    if let (Some(fs), Some(fe)) = (span.filter_start, span.filter_end) {
        let cond_sql = call_sql[fs..fe].trim().to_string();
        let raw_arg = call_sql[span.args_start..span.args_end].trim();
        let target = if span.distinct { raw_arg.get(8..).map(str::trim).unwrap_or(raw_arg) } else { raw_arg };
        let target = if target == "*" { "1" } else { target };
        return Some(SingleBranch { cond_sql, then_sql: target.to_string(), else_sql: None });
    }
    let arg_sql = &call_sql[span.args_start..span.args_end];
    let tokens = tokenize(arg_sql, "\"@exp\"");
    let mut lo = 0;
    let mut hi = tokens.len();
    if span.distinct && matches!(tokens.get(lo).map(|t| &t.kind), Some(TokenKind::Word(w)) if w == "distinct") {
        lo += 1;
    }
    while hi > lo + 2 && matches!(tokens[lo].kind, TokenKind::LParen) && matching_rparen_tok(&tokens, lo) == Some(hi - 1) {
        lo += 1;
        hi -= 1;
    }
    // Support `IF(cond, then_val, NULL)` / `IIF(cond, then_val, NULL)` alongside `CASE WHEN`.
    if hi > lo + 2
        && matches!(&tokens[lo].kind, TokenKind::Word(w) if w == "if" || w == "iif")
        && matches!(tokens[lo + 1].kind, TokenKind::LParen)
        && matching_rparen_tok(&tokens, lo + 1) == Some(hi - 1)
    {
        let mut commas = Vec::new();
        let mut depth_p = 0i32;
        for (idx, tok) in tokens.iter().enumerate().take(hi - 1).skip(lo + 2) {
            match tok.kind {
                TokenKind::LParen => depth_p += 1,
                TokenKind::RParen => depth_p -= 1,
                TokenKind::Comma if depth_p == 0 => commas.push(idx),
                _ => {}
            }
        }
        if commas.len() == 2 {
            let cond_sql = arg_sql[tokens[lo + 1].end..tokens[commas[0]].start].trim().to_string();
            let then_sql = arg_sql[tokens[commas[0]].end..tokens[commas[1]].start].trim().to_string();
            let else_sql = arg_sql[tokens[commas[1]].end..tokens[hi - 1].start].trim().to_string();
            if else_sql.eq_ignore_ascii_case("null") {
                return Some(SingleBranch { cond_sql, then_sql, else_sql: Some(else_sql) });
            }
        }
        return None;
    }
    if hi <= lo || !matches!(&tokens[lo].kind, TokenKind::Word(w) if w == "case") {
        return None;
    }
    if find_matching_case_end(&tokens, lo) != Some(hi - 1) {
        return None;
    }
    // Must be searched CASE (immediate WHEN right after CASE) with exactly 1 WHEN branch.
    if !matches!(tokens.get(lo + 1).map(|t| &t.kind), Some(TokenKind::Word(w)) if w == "when") {
        return None;
    }
    let mut when_positions = Vec::new();
    let mut then_pos = None;
    let mut else_pos = None;
    let mut depth_p = 0i32;
    let mut depth_c = 0i32;
    for (idx, tok) in tokens.iter().enumerate().take(hi - 1).skip(lo + 1) {
        match &tok.kind {
            TokenKind::LParen => depth_p += 1,
            TokenKind::RParen => depth_p -= 1,
            TokenKind::Word(w) if w == "case" => depth_c += 1,
            TokenKind::Word(w) if w == "end" => depth_c -= 1,
            TokenKind::Word(w) if depth_p == 0 && depth_c == 0 => {
                if w == "when" {
                    when_positions.push(idx);
                } else if w == "then" && then_pos.is_none() {
                    then_pos = Some(idx);
                } else if w == "else" && else_pos.is_none() {
                    else_pos = Some(idx);
                }
            }
            _ => {}
        }
    }
    if when_positions.len() != 1 {
        return None;
    }
    let w_idx = when_positions[0];
    let t_idx = then_pos?;
    let cond_sql = arg_sql[tokens[w_idx].end..tokens[t_idx].start].trim().to_string();
    let (then_end, else_sql) = match else_pos {
        Some(e_idx) => {
            let es = arg_sql[tokens[e_idx].end..tokens[hi - 1].start].trim().to_string();
            // Only allow ELSE NULL when extracting WHERE conjuncts; a non-NULL ELSE would
            // produce rows for non-matching dim predicates, which WHERE would drop.
            if !es.eq_ignore_ascii_case("null") {
                return None;
            }
            (tokens[e_idx].start, Some(es))
        }
        None => (tokens[hi - 1].start, None),
    };
    let then_sql = arg_sql[tokens[t_idx].end..then_end].trim().to_string();
    Some(SingleBranch { cond_sql, then_sql, else_sql })
}

/// Splits a boolean condition at top-level `AND` keywords (respecting parens,
/// nested `CASE ... END`, and `BETWEEN x AND y`).
fn split_top_level_and(cond: &str) -> Vec<String> {
    let mut trimmed = cond.trim();
    loop {
        let toks = tokenize(trimmed, "\"@exp\"");
        if toks.len() >= 2
            && matches!(toks[0].kind, TokenKind::LParen)
            && matching_rparen_tok(&toks, 0) == Some(toks.len() - 1)
        {
            trimmed = trimmed[toks[0].end..toks[toks.len() - 1].start].trim();
        } else {
            break;
        }
    }
    let cond = trimmed;
    let tokens = tokenize(cond, "\"@exp\"");
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut depth_p = 0i32;
    let mut depth_c = 0i32;
    let mut pending_between = false;
    for tok in &tokens {
        match &tok.kind {
            TokenKind::LParen => depth_p += 1,
            TokenKind::RParen => depth_p -= 1,
            TokenKind::Word(w) if w == "case" => depth_c += 1,
            TokenKind::Word(w) if w == "end" => depth_c -= 1,
            TokenKind::Word(w) if depth_p == 0 && depth_c == 0 && w == "between" => {
                pending_between = true;
            }
            TokenKind::Word(w) if depth_p == 0 && depth_c == 0 && w == "and" => {
                if pending_between {
                    pending_between = false;
                } else {
                    let s = cond[seg_start..tok.start].trim();
                    if !s.is_empty() {
                        parts.push(s.to_string());
                    }
                    seg_start = tok.end;
                }
            }
            _ => {}
        }
    }
    let tail = cond[seg_start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

fn canonicalize_dim_refs(sql: &str, dims: &[(&Field, String)]) -> String {
    let tokens = tokenize(sql, "\"@exp\"");
    let mut reps = Vec::new();
    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            if *tag == RefTag::Untyped {
                if let Some((f, _)) = dims.iter().find(|(f, raw)| {
                    f.name.trim().eq_ignore_ascii_case(name.trim())
                        || raw.trim().eq_ignore_ascii_case(&sql[tok.start..tok.end].trim())
                }) {
                    reps.push((tok.start, tok.end, format!("[{}]@d", f.name)));
                }
            }
        }
    }
    if reps.is_empty() { sql.to_string() } else { splice(sql, &reps) }
}

fn canonicalize_all_refs(
    sql: &str,
    calc: &Projection,
    query: &Query,
    semantic: &SemanticModel,
    alias: &str,
) -> Result<String> {
    let tokens = tokenize(sql, "\"@exp\"");
    let mut reps = Vec::new();
    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            let raw = &sql[tok.start..tok.end];
            match resolve_bracket_ref(name, *tag, raw, calc, query, semantic, alias)? {
                RefTarget::Measure { field, .. } => {
                    reps.push((tok.start, tok.end, format!("[{}]@m", field.name)));
                }
                RefTarget::Dimension { field, .. } => {
                    reps.push((tok.start, tok.end, format!("[{}]@d", field.name)));
                }
                RefTarget::DimCalc { .. } => {}
            }
        }
    }
    Ok(if reps.is_empty() { sql.to_string() } else { splice(sql, &reps) })
}

// ------------------------------------------------ Rule 4a/4b: row pushdown

#[allow(clippy::too_many_arguments)]
fn pushdown_row_grain(
    state: &mut State<'_>,
    calc: &Projection,
    query: &Query,
    alias: &str,
    inlined_call: &str,
    normalized_sql: &str,
    span: &AggregateSpan,
    measures: &[(&Field, String, Option<String>, Option<usize>)],
    dims: &[(&Field, String)],
    conditional_sum: bool,
    peer_slice: Option<PeerSlice>,
    label: &str,
    data_type: &str,
) -> Result<SpanOutcome> {
    // Helper: Rule 4a filtered-slice lowering fallback for `sum(case when <dim_cond> then [M] end)`
    // (or `sum([M]) filter (where <dim_cond>)`) when `M` is non-unwrappable
    // (`count(distinct ...)`, compound ratio, or rule-bearing measure).
    let maybe_slice_fork = || -> Result<Option<SpanOutcome>> {
        if conditional_sum && measures.len() == 1 {
            let m = measures[0].0;
            if let Some(ew) = try_rule4a_slice_fork(inlined_call, span, m, calc, query, state.semantic, alias)? {
                return Ok(Some(SpanOutcome::Synthetic {
                    field_uid: m.uid.clone(),
                    field_name: m.name.clone(),
                    peer_slice: peer_slice.clone(),
                    extra_where: Some(ew),
                }));
            }
        }
        Ok(None)
    };

    // Verify no measure carries semantic rules (exclusions, inclusions, snapshot).
    for (m, _, _, _) in measures {
        if m.exclusion_type.is_some() || !m.exclusions.is_empty() || m.inclusions.is_some() || m.snapshot.is_some() {
            if let Some(forked) = maybe_slice_fork()? {
                return Ok(forked);
            }
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" cannot push `{}(...)` to row grain over measure \"{}\", which carries semantic aggregation rules (exclusion/inclusion/snapshot). Use an explicit `lod` instead.",
                span.func, m.name
            )));
        }
    }

    let dim_ids: Vec<Id> = dims.iter().map(|(d, _)| d.id).collect();
    // Candidate host tables: must hold expressions for ALL measures in the call AND reach all dims in the call.
    let candidate_tables: Vec<&zsql_semantic::Table> = state
        .universes
        .bases
        .iter()
        .filter(|b| {
            measures.iter().all(|(m, _, _, _)| state.semantic.expression_for(b.root.id, m.id).is_some())
                && dim_ids.iter().all(|did| b.has_dimension(*did))
        })
        .map(|b| b.root)
        .collect();

    if candidate_tables.is_empty() {
        let m_names: Vec<&str> = measures.iter().map(|(m, _, _, _)| m.name.as_str()).collect();
        if measures.len() > 1 {
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" combines measures from different tables ({}) inside `{}(...)`. Compute them in separate aggregate calls or specify an explicit `lod` (e.g. `lod: {{\"include\": [...]}}`).",
                m_names.join(", "),
                span.func
            )));
        }
        let d_names: Vec<&str> = dims.iter().map(|(d, _)| d.name.as_str()).collect();
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" references {} alongside {} inside `{}(...)`, which no table reaches together.",
            m_names.join(", "),
            d_names.join(", "),
            span.func
        )));
    }

    let mut per_table: Vec<(&zsql_semantic::Table, String, Vec<String>, Vec<Id>)> = Vec::new();
    let mut last_err: Option<String> = None;

    for table in &candidate_tables {
        let quote = state.quote_for_table(table);
        let mut unwrapped_map: Vec<(Id, String, Vec<String>, Vec<Id>)> = Vec::new();
        let mut ok = true;
        for (m, _, _, _) in measures {
            let Some(exp) = state.semantic.expression_for(table.id, m.id) else {
                ok = false;
                break;
            };
            if !exp.measure_ref_ids.is_empty() {
                last_err = Some(format!(
                    "Calculation \"{alias}\" cannot push `{}(...)` to row grain over compound measure \"{}\" (`{}`). Use an explicit `lod` instead.",
                    span.func,
                    m.name,
                    exp.sql.as_deref().unwrap_or("")
                ));
                ok = false;
                break;
            }
            let raw_exp_sql = exp.sql.as_deref().unwrap_or("");
            let Some(sa) = unwrap_simple_aggregate(raw_exp_sql, &quote) else {
                last_err = Some(format!(
                    "Calculation \"{alias}\" cannot push `{}(...)` to row grain over measure \"{}\" (`{}`): only single top-level `sum`/`min`/`max` expressions can be unwrapped. Use an explicit `lod` instead.",
                    span.func, m.name, raw_exp_sql
                ));
                ok = false;
                break;
            };
            match unwrap_for_outer(&span.func, &sa, conditional_sum) {
                Ok(inner_sql) => {
                    unwrapped_map.push((m.id, inner_sql, exp.column_refs.clone(), exp.dimension_ref_ids.clone()));
                }
                Err(msg) => {
                    last_err = Some(format!(
                        "Calculation \"{alias}\" cannot push `{}(...)` to row grain over measure \"{}\" (`{}`): {msg}",
                        span.func, m.name, raw_exp_sql
                    ));
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }

        // Substitute measure refs with unwrapped expressions and canonicalize dim refs.
        let tokens = tokenize(normalized_sql, "\"@exp\"");
        let mut reps: Vec<(usize, usize, String)> = Vec::new();
        for tok in &tokens {
            if let TokenKind::BracketRef { name, tag } = &tok.kind {
                let raw = &normalized_sql[tok.start..tok.end];
                match resolve_bracket_ref(name, *tag, raw, calc, query, state.semantic, alias)? {
                    RefTarget::Measure { field, .. } => {
                        if let Some((_, inner, _, _)) = unwrapped_map.iter().find(|(id, _, _, _)| *id == field.id) {
                            let rep = if is_single_ident(inner, &quote) { inner.clone() } else { format!("({inner})") };
                            reps.push((tok.start, tok.end, rep));
                        }
                    }
                    RefTarget::Dimension { field, .. } => {
                        reps.push((tok.start, tok.end, format!("[{}]@d", field.name)));
                    }
                    RefTarget::DimCalc { .. } => {}
                }
            }
        }
        let table_sql = splice(normalized_sql, &reps);
        let mut col_refs: Vec<String> = Vec::new();
        let mut table_dim_ids: Vec<Id> = dim_ids.clone();
        for (_, _, cols, d_ids) in unwrapped_map {
            for c in cols {
                if !col_refs.contains(&c) {
                    col_refs.push(c);
                }
            }
            for d in d_ids {
                if !table_dim_ids.contains(&d) {
                    table_dim_ids.push(d);
                }
            }
        }
        per_table.push((table, table_sql, col_refs, table_dim_ids));
    }

    if per_table.is_empty() {
        if let Some(forked) = maybe_slice_fork()? {
            return Ok(forked);
        }
        return Err(Error::Resolution(last_err.unwrap_or_else(|| {
            format!("Calculation \"{alias}\" cannot push `{}(...)` to row grain.", span.func)
        })));
    }

    let (_, uid, name) = state.register_synthetic(label, data_type, per_table);
    Ok(SpanOutcome::Synthetic { field_uid: uid, field_name: name, peer_slice, extra_where: None })
}

fn unwrap_for_outer(outer_func: &str, sa: &SimpleAggregate, conditional_sum: bool) -> std::result::Result<String, &'static str> {
    if sa.distinct {
        return Err("`DISTINCT` aggregates cannot be unwrapped to row grain; use an explicit `lod` or filtered projection.");
    }
    match sa.func.as_str() {
        "sum" | "min" | "max" => Ok(sa.inner.clone()),
        "avg" => {
            if outer_func == "avg" {
                Ok(sa.inner.clone())
            } else {
                Err("`avg(...)` measures cannot be overridden by a different aggregate at row grain; use an explicit `lod`.")
            }
        }
        "count" => {
            if conditional_sum {
                if sa.wild && sa.inner == "*" {
                    Ok("1".to_string())
                } else if sa.wild {
                    // `count(*) filter (where cond)` already unwrapped to `CASE WHEN cond THEN 1 END`.
                    Ok(sa.inner.clone())
                } else {
                    Ok(format!("CASE WHEN ({}) IS NOT NULL THEN 1 END", sa.inner))
                }
            } else {
                Err("`count(...)` measures cannot be unwrapped to row grain; use an explicit `lod` instead.")
            }
        }
        _ => Err("expression is not row-unwrappable; use an explicit `lod` instead."),
    }
}

fn is_single_ident(sql: &str, quote: &str) -> bool {
    let toks = tokenize(sql, quote);
    toks.len() == 1 && matches!(toks[0].kind, TokenKind::Word(_) | TokenKind::QuotedIdent(_) | TokenKind::Number)
}

// ------------------------------------------------ Rule 4c: auto-include

#[allow(clippy::too_many_arguments)]
fn register_auto_include(
    state: &mut State<'_>,
    query: &Query,
    alias: &str,
    label: &str,
    data_type: &str,
    entity_dims: &[&Field],
    measures: &[(&Field, String, Option<String>, Option<usize>)],
    extra_where: Vec<ExtraWhere>,
    peer_slice: Option<PeerSlice>,
    outer_sql: String,
) -> Result<SpanOutcome> {
    // Placeholder synthetic measure anchored on the first measure's host tables
    // so the main resolver picks the right datasource; `visitors::auto_include`
    // replaces it with the real isolated 2-stage sub-graph + `re_agg` Merge.
    let first_m = measures[0].0;
    let q_dim_ids: Vec<Id> = query
        .projections
        .iter()
        .filter(|p| !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension))
        .filter_map(|p| p.field_uid.as_deref().and_then(|u| state.semantic.field_by_uid(u, Some(FieldKind::Dimension))))
        .map(|f| f.id)
        .collect();

    let mut anchor_tables: Vec<&zsql_semantic::Table> = state
        .universes
        .bases
        .iter()
        .filter(|b| b.has_measure(first_m.id) && q_dim_ids.iter().all(|d| b.has_dimension(*d)))
        .map(|b| b.root)
        .collect();
    if anchor_tables.is_empty() {
        anchor_tables = state.universes.bases.iter().filter(|b| b.has_measure(first_m.id)).map(|b| b.root).collect();
    }
    if anchor_tables.is_empty() {
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" references measure \"{}\", which has no resolvable table.",
            first_m.name
        )));
    }

    let (name, uid) = state.unique_syn_name(&format!("lod_{label}"));
    let field_id = state.fresh();
    state.fields.push(Field::measure(field_id, uid.clone(), name.clone(), DataType::from_name(data_type)));
    for table in anchor_tables {
        let eid = state.fresh();
        let pid = state.fresh();
        state.expressions.push(Expression::over_dimensions(eid, table.id, field_id, "0".to_string(), vec![]));
        state.paths.push(Path::at_root(pid, table, field_id, FieldKind::Measure));
    }
    state.made.push(MadeField { name: name.clone(), uid: uid.clone(), data_type: data_type.to_string(), signature: vec![] });

    let outer_dim_uids: Vec<String> = entity_dims.iter().map(|d| d.uid.clone()).collect();
    let measure_uids: Vec<String> = measures.iter().map(|(m, _, _, _)| m.uid.clone()).collect();

    state.auto_includes.push(AutoIncludeSpec {
        field_id,
        field_uid: uid.clone(),
        field_name: name.clone(),
        calc_alias: alias.to_string(),
        include_dim_uids: outer_dim_uids.clone(),
        measure_uids: measure_uids.clone(),
        extra_where,
        outer_sql,
        outer_dim_uids,
        outer_measure_uids: measure_uids,
    });
    state.changed = true;
    Ok(SpanOutcome::Synthetic { field_uid: uid, field_name: name, peer_slice, extra_where: None })
}

// ------------------------------------------------ filtered-alias & Rule 4a slice helpers

fn spec_slice_key(p: &Projection) -> String {
    if p.filters.is_empty() && !p.override_filters {
        return String::new();
    }
    let mut parts: Vec<String> = p
        .filters
        .iter()
        .map(|f| {
            format!(
                "{}:{}:{:?}:{:?}:{:?}",
                f.field_uid,
                f.predicate.name(),
                f.filter_value,
                f.filter_value_end,
                f.top_n_measure
            )
        })
        .collect();
    parts.sort();
    format!("ov={}|{}", p.override_filters, parts.join(";"))
}

fn extract_peer_slice(
    measures: &[(&Field, String, Option<String>, Option<usize>)],
    query: &Query,
    alias: &str,
    func: &str,
) -> Result<Option<PeerSlice>> {
    let mut chosen_key: Option<String> = None;
    let mut chosen_slice: Option<PeerSlice> = None;
    for (_, _, _, peer_idx) in measures {
        let (key, slice) = match peer_idx {
            Some(pi) => {
                let peer = &query.projections[*pi];
                let k = spec_slice_key(peer);
                if k.is_empty() {
                    (String::new(), None)
                } else {
                    (
                        k,
                        Some(PeerSlice {
                            filters: peer.filters.clone(),
                            filter_tree: peer.filter_tree.clone(),
                            override_filters: peer.override_filters,
                        }),
                    )
                }
            }
            None => (String::new(), None),
        };
        match &chosen_key {
            None => {
                chosen_key = Some(key);
                chosen_slice = slice;
            }
            Some(prev) if *prev == key => {}
            Some(_) => {
                return Err(Error::Resolution(format!(
                    "Calculation \"{alias}\" mixes differently filtered measure aliases inside one `{func}(...)` call. Compute each filtered slice in its own aggregate call."
                )));
            }
        }
    }
    Ok(chosen_slice)
}

/// Merges a peer projection's filters with the outer calculation's own filters
/// (intersecting by default, or overriding same-field peer filters when
/// `outer.override_filters == true`).
fn merge_spec_slice(peer: PeerSlice, outer: &Projection, alias: &str) -> Result<PeerSlice> {
    if outer.filters.is_empty() && !outer.override_filters {
        return Ok(peer);
    }
    let outer_uids: Vec<&str> = outer.filters.iter().map(|f| f.field_uid.as_str()).collect();
    let kept_peer: Vec<zsql_spec::Filter> = if outer.override_filters {
        if let Some(pt) = &peer.filter_tree {
            for uid in &outer_uids {
                if spec_field_in_or(pt, &peer.filters, uid) {
                    return Err(Error::Resolution(format!(
                        "override_filters on \"{alias}\" cannot override a field inside an OR branch of the referenced filtered projection."
                    )));
                }
            }
        }
        peer.filters.iter().filter(|f| !outer_uids.contains(&f.field_uid.as_str())).cloned().collect()
    } else {
        peer.filters.clone()
    };
    let kept_refs: Vec<String> = kept_peer.iter().map(|f| f.reference.clone()).collect();
    let peer_tree = peer
        .filter_tree
        .as_ref()
        .and_then(|t| prune_spec_tree(t, &kept_refs))
        .or_else(|| {
            (!kept_refs.is_empty())
                .then(|| zsql_spec::Tree::Group("and".into(), kept_refs.iter().cloned().map(zsql_spec::Tree::Leaf).collect()))
        });
    let outer_tree = outer.filter_tree.clone().or_else(|| {
        (!outer.filters.is_empty())
            .then(|| zsql_spec::Tree::Group("and".into(), outer.filters.iter().map(|f| zsql_spec::Tree::Leaf(f.reference.clone())).collect()))
    });
    let mut filters = kept_peer;
    filters.extend(outer.filters.iter().cloned());
    let filter_tree = match (peer_tree, outer_tree) {
        (None, None) => None,
        (Some(a), None) | (None, Some(a)) => Some(a),
        (Some(a), Some(b)) => Some(zsql_spec::Tree::Group("and".into(), vec![a, b])),
    };
    Ok(PeerSlice { filters, filter_tree, override_filters: peer.override_filters || outer.override_filters })
}

fn spec_field_in_or(tree: &zsql_spec::Tree, filters: &[zsql_spec::Filter], field_uid: &str) -> bool {
    fn walk(t: &zsql_spec::Tree, filters: &[zsql_spec::Filter], uid: &str, under_or: bool) -> bool {
        match t {
            zsql_spec::Tree::Leaf(r) => under_or && filters.iter().find(|f| f.reference == *r).is_some_and(|f| f.field_uid == uid),
            zsql_spec::Tree::Group(op, kids) => {
                let is_or = under_or || op.eq_ignore_ascii_case("or");
                kids.iter().any(|k| walk(k, filters, uid, is_or))
            }
        }
    }
    walk(tree, filters, field_uid, false)
}

fn prune_spec_tree(tree: &zsql_spec::Tree, keep: &[String]) -> Option<zsql_spec::Tree> {
    match tree {
        zsql_spec::Tree::Leaf(r) => keep.contains(r).then(|| zsql_spec::Tree::Leaf(r.clone())),
        zsql_spec::Tree::Group(op, kids) => {
            let kept: Vec<zsql_spec::Tree> = kids.iter().filter_map(|k| prune_spec_tree(k, keep)).collect();
            if kept.is_empty() { None } else { Some(zsql_spec::Tree::Group(op.clone(), kept)) }
        }
    }
}

/// Rule 4a filtered-slice lowering: when `sum(case when <dim_cond> then [M] end)`
/// (or `sum([M]) filter (where <dim_cond>)`) wraps a single non-unwrappable
/// measure `[M]` (e.g. `count(distinct ...)`, compound ratio, or rule-bearing
/// measure) under a single pure-dimension condition with no non-NULL `ELSE`,
/// extracts the condition as a canonical `ExtraWhere` for §4 slice-forking.
fn try_rule4a_slice_fork(
    inlined_call: &str,
    span: &AggregateSpan,
    measure: &Field,
    calc: &Projection,
    query: &Query,
    semantic: &SemanticModel,
    alias: &str,
) -> Result<Option<ExtraWhere>> {
    let Some(sb) = extract_single_branch_condition(inlined_call, span) else {
        return Ok(None);
    };
    // Verify `then_sql` is solely the single measure bracket ref (optional outer parens).
    let then_toks = tokenize(&sb.then_sql, "\"@exp\"");
    let mut lo = 0;
    let mut hi = then_toks.len();
    while hi > lo + 2
        && matches!(then_toks[lo].kind, TokenKind::LParen)
        && matching_rparen_tok(&then_toks, lo) == Some(hi - 1)
    {
        lo += 1;
        hi -= 1;
    }
    if hi != lo + 1 {
        return Ok(None);
    }
    let TokenKind::BracketRef { name, tag } = &then_toks[lo].kind else {
        return Ok(None);
    };
    let raw = &sb.then_sql[then_toks[lo].start..then_toks[lo].end];
    match resolve_bracket_ref(name, *tag, raw, calc, query, semantic, alias)? {
        RefTarget::Measure { field, .. } if field.id == measure.id => {}
        _ => return Ok(None),
    }

    // Collect pure-dimension refs from `cond_sql` and confirm no measures appear.
    let cond_toks = tokenize(&sb.cond_sql, "\"@exp\"");
    let mut dim_uids: Vec<String> = Vec::new();
    for tok in &cond_toks {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            let r = &sb.cond_sql[tok.start..tok.end];
            match resolve_bracket_ref(name, *tag, r, calc, query, semantic, alias)? {
                RefTarget::Measure { .. } => return Ok(None),
                RefTarget::Dimension { field, .. } => {
                    if !dim_uids.contains(&field.uid) {
                        dim_uids.push(field.uid.clone());
                    }
                }
                RefTarget::DimCalc { .. } => {}
            }
        }
    }
    if dim_uids.is_empty() {
        return Ok(None);
    }
    let canon_sql = canonicalize_all_refs(&sb.cond_sql, calc, query, semantic, alias)?;
    Ok(Some(ExtraWhere { sql: canon_sql, dimension_uids: dim_uids }))
}

// ------------------------------------------------ PostAgg projected-dim guard

/// Every dimension referenced directly by a `CalcKind::PostAgg` calculation
/// must be projected by the query (plain or decorated). If the same dimension
/// is projected multiple times with distinct decorators (e.g. `month(Date)`
/// and `year(Date)`), bare `[Date]` is refused as ambiguous.
fn check_postagg_projected_dims(semantic: &SemanticModel, query: &Query, p: &Projection) -> Result<()> {
    if p.dimension_refs.is_empty() {
        return Ok(());
    }
    let alias = p.alias.as_deref().unwrap_or("");
    let dim_projs: Vec<&Projection> = query
        .projections
        .iter()
        .filter(|q| (q.kind == ProjectionKind::Field && q.field_kind == Some(FieldKind::Dimension)) || q.is_carried())
        .collect();

    let mut unprojected: Vec<String> = Vec::new();
    for uid in &p.dimension_refs {
        let matches: Vec<&Projection> = dim_projs.iter().copied().filter(|q| q.field_uid.as_deref() == Some(uid.as_str())).collect();
        let dim_name = semantic
            .field_by_uid(uid, Some(FieldKind::Dimension))
            .map(|f| f.name.clone())
            .unwrap_or_else(|| uid.clone());
        if matches.is_empty() {
            if !unprojected.contains(&dim_name) {
                unprojected.push(dim_name);
            }
            continue;
        }
        if matches.len() > 1 {
            let distinct_shapes: HashSet<String> = matches
                .iter()
                .map(|m| {
                    let mut decs: Vec<_> = m.decorators.iter().collect();
                    decs.sort_by_key(|d| d.priority());
                    let keys: Vec<_> = decs.iter().map(|d| d.column_key()).collect();
                    serde_json::json!(keys).to_string()
                })
                .collect();
            if distinct_shapes.len() > 1 {
                let aliases: Vec<String> = matches.iter().map(|m| display_alias(semantic, m)).collect();
                return Err(Error::Resolution(format!(
                    "Calculation \"{alias}\" references [{dim_name}], which is projected multiple times with different decorators ({}). Reference the specific projection by its alias instead.",
                    aliases.join(", ")
                )));
            }
        }
    }
    if !unprojected.is_empty() {
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" reads {}, which the query does not project. A post-aggregation calculation can only reference projected dimensions — project {}, wrap the expression in an aggregate, or specify `lod`.",
            unprojected.join(", "),
            unprojected.join(", ")
        )));
    }
    Ok(())
}

// ------------------------------------------------ Phase 3: Explicit LOD decomposition

fn fixed_dims_are_projected(query: &Query, dims: &[LodDim]) -> bool {
    let proj_dims: Vec<&Projection> = query
        .projections
        .iter()
        .filter(|p| !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension))
        .collect();
    dims.iter().all(|d| {
        proj_dims.iter().any(|p| {
            p.field_uid.as_deref() == Some(d.field_uid.as_str())
                && p.decorators
                    .iter()
                    .map(zsql_spec::Decorator::column_key)
                    .eq(d.decorators.iter().map(zsql_spec::Decorator::column_key))
        })
    })
}

fn unique_syn_dim_name(state: &State<'_>, base_label: &str) -> (String, String) {
    let mut name = format!("{SYNTHETIC_DIMENSION}{base_label}");
    let mut n = 1;
    loop {
        let taken_local = state.fields.iter().any(|f| f.name.eq_ignore_ascii_case(&name));
        let taken_model = state.semantic.field_by_name(&name, FieldKind::Dimension).is_some();
        if !taken_local && !taken_model {
            let uid = name.to_lowercase();
            return (name, uid);
        }
        n += 1;
        name = format!("{SYNTHETIC_DIMENSION}{base_label}#{n}");
    }
}

/// `lod: "row"` on a non-aggregating calculation (e.g. `case when [Revenue] > 100 then 'Big' else 'Small' end`):
/// unwraps every referenced simple measure to its row-level expression and registers
/// a synthetic dimension (`syndir:`) layered over the semantic model so it enters `GROUP BY`.
fn decompose_row_dim_calc(state: &mut State<'_>, query: &mut Query, idx: usize) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "string".into());

    let inlined = inline_dim_calcs(&raw_sql, &calc, query, state.semantic, &alias, &mut vec![])?;
    let tokens = tokenize(&inlined, "\"@exp\"");
    let mut measures: Vec<&Field> = Vec::new();
    let mut dims: Vec<&Field> = Vec::new();
    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            let raw = &inlined[tok.start..tok.end];
            match resolve_bracket_ref(name, *tag, raw, &calc, query, state.semantic, &alias)? {
                RefTarget::Measure { field, peer_idx, .. } => {
                    if let Some(pidx) = peer_idx {
                        if query.projections[pidx].is_filtered() {
                            return Err(Error::Resolution(format!(
                                "Calculation \"{alias}\" with lod: \"row\" cannot reference filtered projection \"{}\"; apply the filter directly on the query or remove lod: \"row\".",
                                query.projections[pidx].alias.as_deref().unwrap_or(name)
                            )));
                        }
                    }
                    if !measures.iter().any(|f| f.id == field.id) {
                        measures.push(field);
                    }
                }
                RefTarget::Dimension { field, .. } => {
                    if !dims.iter().any(|f| f.id == field.id) {
                        dims.push(field);
                    }
                }
                RefTarget::DimCalc { .. } => {}
            }
        }
    }

    for m in &measures {
        if m.exclusion_type.is_some() || !m.exclusions.is_empty() || m.inclusions.is_some() || m.snapshot.is_some() {
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" with lod: \"row\" cannot unwrap rule-bearing measure \"{}\".",
                m.name
            )));
        }
    }

    let dim_ids: Vec<Id> = dims.iter().map(|d| d.id).collect();
    let candidate_tables: Vec<&zsql_semantic::Table> = state
        .universes
        .bases
        .iter()
        .filter(|b| {
            measures.iter().all(|m| state.semantic.expression_for(b.root.id, m.id).is_some())
                && dim_ids.iter().all(|did| b.has_dimension(*did))
        })
        .map(|b| b.root)
        .collect();

    if candidate_tables.is_empty() {
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" with lod: \"row\" references fields that no single table reaches together."
        )));
    }

    let mut per_table: Vec<(&zsql_semantic::Table, String, Vec<String>, Vec<Id>)> = Vec::new();
    let mut last_err: Option<String> = None;

    for table in &candidate_tables {
        let quote = state.quote_for_table(table);
        let mut unwrapped: Vec<(Id, String, Vec<String>, Vec<Id>)> = Vec::new();
        let mut ok = true;
        for m in &measures {
            let Some(exp) = state.semantic.expression_for(table.id, m.id) else {
                ok = false;
                break;
            };
            if !exp.measure_ref_ids.is_empty() {
                last_err = Some(format!(
                    "Calculation \"{alias}\" with lod: \"row\" cannot unwrap compound measure \"{}\" (`{}`).",
                    m.name,
                    exp.sql.as_deref().unwrap_or("")
                ));
                ok = false;
                break;
            }
            let raw_exp = exp.sql.as_deref().unwrap_or("");
            let Some(sa) = unwrap_simple_aggregate(raw_exp, &quote) else {
                last_err = Some(format!(
                    "Calculation \"{alias}\" with lod: \"row\" cannot unwrap measure \"{}\" (`{}`): only single top-level `sum`/`avg`/`min`/`max` expressions can be unwrapped to row grain.",
                    m.name, raw_exp
                ));
                ok = false;
                break;
            };
            if sa.distinct || !matches!(sa.func.as_str(), "sum" | "avg" | "min" | "max") {
                last_err = Some(format!(
                    "Calculation \"{alias}\" with lod: \"row\" cannot unwrap `{}` measure \"{}\" (`{}`) to row grain.",
                    sa.func, m.name, raw_exp
                ));
                ok = false;
                break;
            }
            unwrapped.push((m.id, sa.inner, exp.column_refs.clone(), exp.dimension_ref_ids.clone()));
        }
        if !ok {
            continue;
        }
        let mut reps: Vec<(usize, usize, String)> = Vec::new();
        for tok in &tokens {
            if let TokenKind::BracketRef { name, tag } = &tok.kind {
                let raw = &inlined[tok.start..tok.end];
                match resolve_bracket_ref(name, *tag, raw, &calc, query, state.semantic, &alias)? {
                    RefTarget::Measure { field, .. } => {
                        if let Some((_, inner, _, _)) = unwrapped.iter().find(|(id, _, _, _)| *id == field.id) {
                            let rep = if is_single_ident(inner, &quote) { inner.clone() } else { format!("({inner})") };
                            reps.push((tok.start, tok.end, rep));
                        }
                    }
                    RefTarget::Dimension { field, .. } => {
                        reps.push((tok.start, tok.end, format!("[{}]@d", field.name)));
                    }
                    RefTarget::DimCalc { .. } => {}
                }
            }
        }
        let table_sql = format!("({})", splice(&inlined, &reps));
        let mut col_refs: Vec<String> = Vec::new();
        let mut table_dim_ids: Vec<Id> = dim_ids.clone();
        for (_, _, cols, d_ids) in unwrapped {
            for c in cols {
                if !col_refs.contains(&c) {
                    col_refs.push(c);
                }
            }
            for d in d_ids {
                if !table_dim_ids.contains(&d) {
                    table_dim_ids.push(d);
                }
            }
        }
        per_table.push((table, table_sql, col_refs, table_dim_ids));
    }

    if per_table.is_empty() {
        return Err(Error::Resolution(last_err.unwrap_or_else(|| {
            format!("Calculation \"{alias}\" with lod: \"row\" cannot be unwrapped to row grain.")
        })));
    }

    let (name, uid) = unique_syn_dim_name(state, &alias);
    let field_id = state.fresh();
    state.fields.push(Field::dimension(field_id, uid.clone(), name, DataType::from_name(&data_type)));
    for (table, sql, col_refs, d_ids) in per_table {
        let eid = state.fresh();
        let pid = state.fresh();
        state.expressions.push(Expression::synthetic(eid, table.id, field_id, sql, col_refs, d_ids));
        state.paths.push(Path::at_root(pid, table, field_id, FieldKind::Dimension));
    }

    let p = &mut query.projections[idx];
    p.kind = ProjectionKind::Field;
    p.field_uid = Some(uid);
    p.field_kind = Some(FieldKind::Dimension);
    p.sql = None;
    p.calc_kind = None;
    p.lod = None;
    p.dimension_refs = vec![];
    p.measure_refs = vec![];
    p.projection_refs = vec![];
    state.inferred_lods.push(InferredLod { calculation: alias, inferred_lod: json!("row") });
    state.changed = true;
    Ok(())
}

/// Expands `Dimension` and `PostAgg` peer calc aliases recursively inside a `lod`
/// formula, normalizes any `FILTER (WHERE ...)` to `CASE WHEN`, canonicalizes
/// every reference to `[Name]@m` / `[Name]@d`, and collects measure + dim uids.
fn expand_lod_formula(
    sql: &str,
    calc: &Projection,
    query: &Query,
    state: &State<'_>,
    alias: &str,
    normalize_filters: bool,
) -> Result<(String, Vec<String>, Vec<String>, Vec<(&'static str, String)>)> {
    fn expand_peers(
        sql: &str,
        owner: &Projection,
        query: &Query,
        semantic: &SemanticModel,
        outer_alias: &str,
        visiting: &mut Vec<usize>,
    ) -> Result<String> {
        let tokens = tokenize(sql, "\"@exp\"");
        let mut reps: Vec<(usize, usize, String)> = Vec::new();
        for tok in &tokens {
            if let TokenKind::BracketRef { name, tag } = &tok.kind {
                if *tag == RefTag::Untyped {
                    let want = name.trim().to_lowercase();
                    if let Some((pi, peer)) = query
                        .projections
                        .iter()
                        .enumerate()
                        .find(|(_, q)| q.reference != owner.reference && display_alias(semantic, q).trim().to_lowercase() == want)
                    {
                        if peer.is_calculation() {
                            if peer.has_lod()
                                || peer.decorators.iter().any(|d| {
                                    matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize)
                                })
                            {
                                return Err(Error::Resolution(format!(
                                    "Calculation \"{outer_alias}\" cannot reference decorated or LOD calculation \"{}\".",
                                    display_alias(semantic, peer)
                                )));
                            }
                            if visiting.contains(&pi) {
                                return Err(Error::Resolution(format!(
                                    "Calculation \"{outer_alias}\" has a circular reference through \"{}\".",
                                    display_alias(semantic, peer)
                                )));
                            }
                            let peer_sql = peer.sql.as_deref().unwrap_or_default();
                            visiting.push(pi);
                            let inner = expand_peers(peer_sql, peer, query, semantic, outer_alias, visiting)?;
                            visiting.pop();
                            reps.push((tok.start, tok.end, format!("({inner})")));
                        }
                    }
                }
            }
        }
        Ok(if reps.is_empty() { sql.to_string() } else { splice(sql, &reps) })
    }

    let mut expanded = expand_peers(sql, calc, query, state.semantic, alias, &mut vec![])?;

    if normalize_filters {
        let (spans, _) = analyze_aggregates(&expanded, state.agg_refs, "\"@exp\"");
        let mut reps = Vec::new();
        for span in &spans {
            if span.filter_start.is_some() {
                let raw_call = &expanded[span.start..span.end];
                let shifted = AggregateSpan {
                    func: span.func.clone(),
                    start: 0,
                    end: raw_call.len(),
                    args_start: span.args_start - span.start,
                    args_end: span.args_end - span.start,
                    filter_start: span.filter_start.map(|x| x - span.start),
                    filter_end: span.filter_end.map(|x| x - span.start),
                    distinct: span.distinct,
                    measures: span.measures.clone(),
                    dimensions: span.dimensions.clone(),
                    aliases: span.aliases.clone(),
                };
                reps.push((span.start, span.end, normalize_filter_to_case(raw_call, &shifted)));
            }
        }
        if !reps.is_empty() {
            expanded = splice(&expanded, &reps);
        }
    }

    let tokens = tokenize(&expanded, "\"@exp\"");
    let mut reps: Vec<(usize, usize, String)> = Vec::new();
    let mut measure_uids: Vec<String> = Vec::new();
    let mut dim_uids: Vec<String> = Vec::new();
    let mut target_entity_dims: Vec<(&'static str, String)> = Vec::new();

    for tok in &tokens {
        if let TokenKind::BracketRef { name, tag } = &tok.kind {
            let raw = &expanded[tok.start..tok.end];
            match resolve_bracket_ref(name, *tag, raw, calc, query, state.semantic, alias)? {
                RefTarget::Measure { field, peer_idx, .. } => {
                    if let Some(pidx) = peer_idx {
                        if query.projections[pidx].is_filtered() {
                            return Err(Error::Resolution(format!(
                                "Calculation \"{alias}\" with explicit `lod` cannot reference filtered projection \"{}\" in v1; place the filter directly on \"{alias}\" instead.",
                                query.projections[pidx].alias.as_deref().unwrap_or(name)
                            )));
                        }
                    }
                    if !measure_uids.contains(&field.uid) {
                        measure_uids.push(field.uid.clone());
                    }
                    reps.push((tok.start, tok.end, format!("[{}]@m", field.name)));
                }
                RefTarget::Dimension { field, .. } => {
                    if !dim_uids.contains(&field.uid) {
                        dim_uids.push(field.uid.clone());
                    }
                    reps.push((tok.start, tok.end, format!("[{}]@d", field.name)));
                }
                RefTarget::DimCalc { .. } => {}
            }
        }
    }
    let canon = if reps.is_empty() { expanded } else { splice(&expanded, &reps) };
    // Check if any aggregate call inside `canon` also has a Rule 4c target entity dim not yet listed.
    if normalize_filters {
        let (spans, _) = analyze_aggregates(&canon, state.agg_refs, "\"@exp\"");
        for span in &spans {
            let call_sql = &canon[span.start..span.end];
            let shifted = AggregateSpan {
                func: span.func.clone(),
                start: 0,
                end: call_sql.len(),
                args_start: span.args_start - span.start,
                args_end: span.args_end - span.start,
                filter_start: None,
                filter_end: None,
                distinct: span.distinct,
                measures: span.measures.clone(),
                dimensions: span.dimensions.clone(),
                aliases: span.aliases.clone(),
            };
            if let Ok(CallStructure::AutoInclude { entity_dims, .. }) =
                classify_call_structure(call_sql, &shifted, calc, query, state.semantic, alias)
            {
                for d in entity_dims {
                    if !target_entity_dims.iter().any(|(_, u)| u == &d.uid) {
                        target_entity_dims.push(("entity", d.uid.clone()));
                    }
                }
            }
        }
    }
    Ok((canon, measure_uids, dim_uids, target_entity_dims))
}

fn anchor_measure_tables<'a>(state: &State<'a>, query: &Query, measure_uids: &[String], alias: &str) -> Result<Vec<&'a zsql_semantic::Table>> {
    let first_m = measure_uids
        .first()
        .and_then(|u| {
            state
                .semantic
                .field_by_uid(u, Some(FieldKind::Measure))
                .or_else(|| state.fields.iter().find(|f| f.uid == *u))
        });
    let q_dim_ids: Vec<Id> = query
        .projections
        .iter()
        .filter(|p| !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension))
        .filter_map(|p| p.field_uid.as_deref().and_then(|u| state.semantic.field_by_uid(u, Some(FieldKind::Dimension))))
        .map(|f| f.id)
        .collect();

    let mut tables: Vec<&zsql_semantic::Table> = match first_m {
        Some(m) => {
            let mut ts: Vec<_> = state
                .universes
                .bases
                .iter()
                .filter(|b| b.has_measure(m.id) && q_dim_ids.iter().all(|d| b.has_dimension(*d)))
                .map(|b| b.root)
                .collect();
            if ts.is_empty() {
                ts = state.universes.bases.iter().filter(|b| b.has_measure(m.id)).map(|b| b.root).collect();
            }
            ts
        }
        None => state
            .universes
            .bases
            .iter()
            .filter(|b| q_dim_ids.iter().all(|d| b.has_dimension(*d)))
            .map(|b| b.root)
            .collect(),
    };
    if tables.is_empty() {
        tables = state.universes.bases.iter().map(|b| b.root).collect();
    }
    if tables.is_empty() {
        return Err(Error::Resolution(format!("LOD calculation \"{alias}\" has no resolvable table.")));
    }
    Ok(tables)
}

fn register_measure_placeholder(
    state: &mut State<'_>,
    query: &Query,
    alias: &str,
    data_type: &str,
    measure_uids: &[String],
) -> Result<(Id, String)> {
    let tables = anchor_measure_tables(state, query, measure_uids, alias)?;
    let (name, uid) = state.unique_syn_name(&format!("lod_{alias}"));
    let field_id = state.fresh();
    state.fields.push(Field::measure(field_id, uid.clone(), name.clone(), DataType::from_name(data_type)));
    for table in tables {
        let eid = state.fresh();
        let pid = state.fresh();
        state.expressions.push(Expression::over_dimensions(eid, table.id, field_id, "0".to_string(), vec![]));
        state.paths.push(Path::at_root(pid, table, field_id, FieldKind::Measure));
    }
    state.made.push(MadeField { name, uid: uid.clone(), data_type: data_type.to_string(), signature: vec![] });
    Ok((field_id, uid))
}

fn decompose_lod_include_calc(
    state: &mut State<'_>,
    query: &mut Query,
    idx: usize,
    mut include_dims: Vec<LodDim>,
    query_filters: LodQueryFilters,
) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "decimal".into());

    let (outer_sql, measure_uids, dim_uids, extra_entities) = expand_lod_formula(&raw_sql, &calc, query, state, &alias, true)?;
    for (_, euid) in extra_entities {
        if !include_dims.iter().any(|d| d.field_uid == euid) {
            include_dims.push(LodDim { field_uid: euid, decorators: vec![] });
        }
    }

    let (field_id, uid) = register_measure_placeholder(state, query, &alias, &data_type, &measure_uids)?;
    let inc_names: Vec<String> = include_dims
        .iter()
        .map(|d| {
            state
                .semantic
                .field_by_uid(&d.field_uid, Some(FieldKind::Dimension))
                .map(|f| f.name.clone())
                .unwrap_or_else(|| d.field_uid.clone())
        })
        .collect();
    state.inferred_lods.push(InferredLod { calculation: alias.clone(), inferred_lod: json!({ "include": inc_names }) });

    state.lod_specs.push(LodSpec::Include {
        field_id,
        calc_alias: alias,
        include_dims,
        measure_uids: measure_uids.clone(),
        outer_sql,
        outer_dim_uids: dim_uids,
        outer_measure_uids: measure_uids,
        query_filters,
    });

    let p = &mut query.projections[idx];
    p.kind = ProjectionKind::Field;
    p.field_uid = Some(uid);
    p.field_kind = Some(FieldKind::Measure);
    p.sql = None;
    p.calc_kind = None;
    p.dimension_refs = vec![];
    p.measure_refs = vec![];
    p.projection_refs = vec![];
    state.changed = true;
    Ok(())
}

fn decompose_lod_fixed_rollup_calc(
    state: &mut State<'_>,
    query: &mut Query,
    idx: usize,
    fixed_dims: Vec<LodDim>,
    query_filters: LodQueryFilters,
) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "decimal".into());

    let (outer_sql, measure_uids, dim_uids, _) = expand_lod_formula(&raw_sql, &calc, query, state, &alias, true)?;
    let (field_id, uid) = register_measure_placeholder(state, query, &alias, &data_type, &measure_uids)?;

    state.lod_specs.push(LodSpec::FixedRollup {
        field_id,
        calc_alias: alias,
        fixed_dims,
        measure_uids: measure_uids.clone(),
        outer_sql,
        outer_dim_uids: dim_uids,
        outer_measure_uids: measure_uids,
        query_filters,
    });

    let p = &mut query.projections[idx];
    p.kind = ProjectionKind::Field;
    p.field_uid = Some(uid);
    p.field_kind = Some(FieldKind::Measure);
    p.sql = None;
    p.calc_kind = None;
    p.dimension_refs = vec![];
    p.measure_refs = vec![];
    p.projection_refs = vec![];
    state.changed = true;
    Ok(())
}

fn decompose_postagg_coarse_lod(
    state: &mut State<'_>,
    query: &mut Query,
    idx: usize,
    kind: LodKind,
    query_filters: LodQueryFilters,
) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "decimal".into());

    let (calc_sql, measure_uids, dim_uids, _) = expand_lod_formula(&raw_sql, &calc, query, state, &alias, false)?;
    let (field_id, uid) = register_measure_placeholder(state, query, &alias, &data_type, &measure_uids)?;
    let proj_ref = calc.reference.clone();

    match kind {
        LodKind::Exclude(exclude_dims) => {
            state.lod_specs.push(LodSpec::Exclude {
                proj_ref,
                placeholder_field_id: Some(field_id),
                calc_alias: alias,
                exclude_dims,
                measure_uids,
                dim_uids,
                calc_sql: Some(calc_sql),
                query_filters,
            });
        }
        LodKind::Fixed(fixed_dims) => {
            state.lod_specs.push(LodSpec::FixedCoarse {
                proj_ref,
                placeholder_field_id: Some(field_id),
                calc_alias: alias,
                fixed_dims,
                measure_uids,
                dim_uids,
                calc_sql: Some(calc_sql),
                query_filters,
            });
        }
        _ => unreachable!(),
    }

    let p = &mut query.projections[idx];
    p.kind = ProjectionKind::Field;
    p.field_uid = Some(uid);
    p.field_kind = Some(FieldKind::Measure);
    p.sql = None;
    p.calc_kind = None;
    p.dimension_refs = vec![];
    p.measure_refs = vec![];
    p.projection_refs = vec![];
    state.changed = true;
    Ok(())
}

fn decompose_fixed_entity_calc(
    state: &mut State<'_>,
    query: &mut Query,
    idx: usize,
    fixed_dims: Vec<LodDim>,
    query_filters: LodQueryFilters,
) -> Result<()> {
    let calc = query.projections[idx].clone();
    let alias = calc.alias.clone().unwrap_or_default();
    let raw_sql = calc.sql.clone().unwrap_or_default();
    let data_type = calc.calculation_data_type.clone().unwrap_or_else(|| "string".into());

    let (entity_sql, measure_uids, dim_uids, _) = expand_lod_formula(&raw_sql, &calc, query, state, &alias, false)?;
    // Guard against referencing dimensions outside `fixed_dims` inside a `lod: fixed` entity expression.
    let fixed_uids: Vec<&str> = fixed_dims.iter().map(|d| d.field_uid.as_str()).collect();
    for duid in &dim_uids {
        if !fixed_uids.contains(&duid.as_str()) {
            let dname = state
                .semantic
                .field_by_uid(duid, Some(FieldKind::Dimension))
                .map(|f| f.name.as_str())
                .unwrap_or(duid.as_str());
            return Err(Error::Resolution(format!(
                "Calculation \"{alias}\" with lod: fixed references dimension \"{dname}\", which is not in its `fixed` grain. Add \"{dname}\" to `fixed` or aggregate it."
            )));
        }
    }

    // Anchor the placeholder dimension `syndir:lod_...` on every base universe that
    // reaches ALL entity key dimensions `fixed_dims`, so every consuming Aggregation/Query
    // node in the main query resolves it cleanly and `visitors::lod` attaches `LEFT JOIN`.
    let key_dim_ids: Vec<Id> = fixed_dims
        .iter()
        .filter_map(|d| state.semantic.field_by_uid(&d.field_uid, Some(FieldKind::Dimension)).map(|f| f.id))
        .collect();
    let tables: Vec<&zsql_semantic::Table> = state
        .universes
        .bases
        .iter()
        .filter(|b| key_dim_ids.iter().all(|did| b.has_dimension(*did)))
        .map(|b| b.root)
        .collect();
    if tables.is_empty() {
        return Err(Error::Resolution(format!(
            "Calculation \"{alias}\" with lod: fixed references entity dimension(s) that no table reaches together."
        )));
    }

    let (name, uid) = unique_syn_dim_name(state, &format!("lod_{alias}"));
    let field_id = state.fresh();
    state.fields.push(Field::dimension(field_id, uid.clone(), name, DataType::from_name(&data_type)));
    for table in tables {
        let eid = state.fresh();
        let pid = state.fresh();
        state.expressions.push(Expression::over_dimensions(eid, table.id, field_id, "''".to_string(), vec![]));
        state.paths.push(Path::at_root(pid, table, field_id, FieldKind::Dimension));
    }

    state.lod_specs.push(LodSpec::FixedEntity {
        field_id,
        calc_alias: alias,
        fixed_dims,
        measure_uids,
        dim_uids,
        entity_sql,
        query_filters,
    });

    let p = &mut query.projections[idx];
    p.kind = ProjectionKind::Field;
    p.field_uid = Some(uid);
    p.field_kind = Some(FieldKind::Dimension);
    p.sql = None;
    p.calc_kind = None;
    p.dimension_refs = vec![];
    p.measure_refs = vec![];
    p.projection_refs = vec![];
    state.changed = true;
    Ok(())
}
