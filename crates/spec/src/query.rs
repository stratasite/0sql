//! The typed query: what the planner reads. A spec lowers into it
//! (`crate::spec::lower`), and it serializes back to a spec.

use crate::Attrs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zsql_semantic::{FieldKind, Predicate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionKind {
    Field,
    Calculation,
    Expansion,
}

/// How a calculation is classified and compiled:
/// - `Dimension`: row/pre-aggregation dimension expression; joins `GROUP BY`.
/// - `Aggregate`: contains at least one grouping aggregate call outside `OVER`;
///   decomposed per call by `decompose.rs`.
/// - `PostAgg`: non-aggregating expression reading a measure (directly, by alias,
///   or transitively) or containing `OVER (...)`; never enters `GROUP BY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalcKind {
    Dimension,
    Aggregate,
    PostAgg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderBy {
    Asc,
    Desc,
}

impl OrderBy {
    pub fn sql(self) -> &'static str {
        match self {
            OrderBy::Asc => "asc",
            OrderBy::Desc => "desc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    First,
    Last,
}

impl NullsOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            NullsOrder::First => "first",
            NullsOrder::Last => "last",
        }
    }
}

/// Deterministic 3-stage filter placement (§8.1):
/// - `PreAgg` (Stage 1): WHERE + global/partitioned `top_n` + Dimension / `lod: "row"` / `lod: fixed` dim filters
/// - `PostAgg` (Stage 2): HAVING / post-merge WHERE (semantic measures, non-window PostAgg, temporalize, contribute, LOD measures)
/// - `PostWindow` (Stage 3): outer wrapper WHERE (window decorators or calculations with `OVER (...)`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilterStage {
    PreAgg = 1,
    PostAgg = 2,
    PostWindow = 3,
}

/// Top-level `order_by` entry decoupling sort priority from projection display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryOrderBy {
    pub projection_ref: String,
    pub dir: OrderBy,
    pub nulls: Option<NullsOrder>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoratorKind {
    Truncate,
    Extract,
    Window,
    Contribute,
    Temporalize,
    Customize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LodQueryFilters {
    #[default]
    Apply,
    Ignore,
    IgnoreExcluded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LodDim {
    pub field_uid: String,
    pub decorators: Vec<Decorator>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LodKind {
    Row,
    Include(Vec<LodDim>),
    Exclude(Vec<LodDim>),
    Fixed(Vec<LodDim>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lod {
    pub kind: LodKind,
    pub query_filters: LodQueryFilters,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decorator {
    pub kind: DecoratorKind,
    pub attrs: Attrs,
}

impl Decorator {
    pub fn str(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).and_then(Value::as_str)
    }
    pub fn grain(&self) -> Option<&str> {
        self.str("grain")
    }
    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.attrs.get(key).and_then(Value::as_bool).unwrap_or(default)
    }
    pub fn int(&self, key: &str) -> Option<i64> {
        self.attrs.get(key).and_then(Value::as_i64)
    }
    pub fn strs(&self, key: &str) -> Vec<String> {
        self.attrs
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// A map attribute such as a window's order_by (`{"-1": "asc"}`).
    pub fn map(&self, key: &str) -> Vec<(String, String)> {
        self.attrs
            .get(key)
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
            .unwrap_or_default()
    }
    pub fn custom(kind: DecoratorKind, attrs: Attrs) -> Decorator {
        Decorator { kind, attrs }
    }
    pub fn inline(&self) -> bool {
        !matches!(self.kind, DecoratorKind::Contribute | DecoratorKind::Temporalize)
    }
    /// Rails applies decorators lowest priority first.
    pub fn priority(&self) -> i32 {
        match self.kind {
            DecoratorKind::Truncate => 0,
            DecoratorKind::Extract => 1,
            DecoratorKind::Contribute => 2,
            DecoratorKind::Temporalize => 3,
            DecoratorKind::Window => 3,
            DecoratorKind::Customize => 10000,
        }
    }
    /// Whether the attribute is absent or null (as opposed to an empty list).
    pub fn is_null(&self, key: &str) -> bool {
        self.attrs.get(key).map(Value::is_null).unwrap_or(true)
    }
    /// The alias the decorator lends to its projection, if any.
    pub fn alias(&self, field_name: &str) -> Option<String> {
        match self.kind {
            DecoratorKind::Truncate => match self.grain() {
                None | Some("raw") => Some(field_name.to_string()),
                Some(g) => Some(format!("{}({})", capitalize(g), field_name)),
            },
            DecoratorKind::Extract => self.str("extract").map(|e| {
                let label = match e {
                    "minute" => "min",
                    "hour" => "hr",
                    "day_of_month" => "dom",
                    "day_of_week" => "dow",
                    "day_of_year" => "doy",
                    "week_of_year" => "woy",
                    "month" => "mon",
                    "quarter" => "qtr",
                    "year" => "yr",
                    "day_name" => "day",
                    "month_name" => "month",
                    "year_month" => "ym",
                    other => other,
                };
                format!("{}({})", label, field_name)
            }),
            DecoratorKind::Window => Some(format!(
                "{} {}({})",
                capitalize(self.str("mode").unwrap_or("")),
                capitalize(self.str("function").unwrap_or("")),
                field_name
            )),
            DecoratorKind::Contribute => {
                Some(if field_name.contains('%') { format!("{field_name} of Total") } else { format!("% {field_name} of Total") })
            }
            DecoratorKind::Temporalize => Some(format!("{}({})", self.transform_label(), field_name)),
            DecoratorKind::Customize => Some(format!("Custom({field_name})")),
        }
    }
    /// Rails `Temporalizer#transform_label`: `LY`, `LQ`, `LM`, `LW`, `D/D`,
    /// and `LP` for `previous_period`, with `%` when percent change.
    pub fn transform_label(&self) -> String {
        let t = self.str("transform").unwrap_or("");
        if t.is_empty() {
            return "ERROR".into();
        }
        let label = if t == "day_over_day" { "D/D".to_string() } else { format!("L{}", t.chars().next().unwrap().to_ascii_uppercase()) };
        if self.bool("percent_change", false) {
            format!("%{label}")
        } else {
            label
        }
    }

    /// Everything except bookkeeping; part of a projection's column identity.
    pub fn column_key(&self) -> Attrs {
        let mut a = self.attrs.clone();
        for k in ["prompt", "share_full_result_set_with_ai", "type"] {
            a.remove(k);
        }
        a
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct Projection {
    pub reference: String,
    pub kind: ProjectionKind,
    pub field_uid: Option<String>,
    pub field_kind: Option<FieldKind>,
    pub alias: Option<String>,
    pub ordinal: Option<i64>,
    pub axis: String,
    pub hidden: bool,
    pub order_by: Option<OrderBy>,
    pub sql: Option<String>,
    pub calc_kind: Option<CalcKind>,
    pub calculation_data_type: Option<String>,
    pub dimension_refs: Vec<String>,
    pub measure_refs: Vec<String>,
    pub projection_refs: Vec<String>,
    /// How a client shows this column, in `zsql_semantic::presentation`'s
    /// shapes; absent, the field's own. Neither is read by the planner.
    pub format: Option<Value>,
    pub display_type: Option<Value>,
    pub decorators: Vec<Decorator>,
    pub parent: Option<String>,
    /// Engine-injected and read-only: rendered, never validated, and not a
    /// measure for the purpose of typing the query.
    pub is_static: bool,
    /// Projection-scoped dimension filters (`ProjectionSpec.filters`).
    pub filters: Vec<Filter>,
    pub filter_tree: Option<Tree>,
    /// When true, projection `filters` replace query-level filters on the same
    /// field(s) instead of intersecting with them.
    pub override_filters: bool,
    /// Explicit Level-of-Detail specification (`"row"`, `include`, `exclude`, `fixed`).
    pub lod: Option<Lod>,
    /// The field reference as the author wrote it in a spec (a uid or a
    /// name, with or without an `@d`/`@m` suffix); kept for error messages
    /// and for serializing back. Absent on definitions loaded from records.
    pub source_ref: Option<String>,
}

impl Projection {
    pub fn is_calculation(&self) -> bool {
        self.kind == ProjectionKind::Calculation
    }
    pub fn calc_kind(&self) -> Option<CalcKind> {
        self.calc_kind
    }
    pub fn is_dimension_calc(&self) -> bool {
        self.is_calculation() && self.calc_kind == Some(CalcKind::Dimension)
    }
    pub fn is_measure_like(&self) -> bool {
        if self.is_calculation() {
            matches!(self.calc_kind, Some(CalcKind::Aggregate | CalcKind::PostAgg))
        } else {
            self.field_kind == Some(FieldKind::Measure) && !self.is_expansion()
        }
    }
    pub fn is_expansion(&self) -> bool {
        self.kind == ProjectionKind::Expansion
    }
    /// A carried expansion column lives on a consumer and points at its definition.
    pub fn is_carried(&self) -> bool {
        self.is_expansion() && self.parent.is_some()
    }
    pub fn is_filtered(&self) -> bool {
        !self.filters.is_empty() || self.override_filters
    }
    pub fn has_lod(&self) -> bool {
        self.lod.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct Filter {
    pub reference: String,
    pub field_uid: String,
    pub field_kind: Option<FieldKind>,
    pub predicate: Predicate,
    pub filter_value: Option<String>,
    pub filter_value_end: Option<String>,
    pub top_n_measure: Option<String>,
    /// The field the filter compares against instead of a value:
    /// `Event Date > Sold Date`. Where one side is a measure, lowering
    /// puts it in `field_uid`, so the filter's own field says whether it
    /// is a HAVING.
    pub value_field: Option<Operand>,
    /// `between`'s upper bound, as a field; set exactly when `value_field` is.
    pub value_end_field: Option<Operand>,
    /// When set, this filter targets the named projection alias (`Projection.reference`)
    /// rather than a semantic model field directly (§8.1).
    pub target_projection: Option<String>,
    /// Partition dimensions for partitioned `top_n` (`partition_by`, §8.2).
    pub partition_by: Vec<String>,
    /// Sort direction for `top_n` (`None` / `Desc` = Top-N; `Asc` = Bottom-N).
    pub top_n_direction: Option<OrderBy>,
    /// When true, `top_n` uses `RANK()` instead of `ROW_NUMBER()` with deterministic tiebreak.
    pub top_n_with_ties: bool,
    /// When `top_n_measure` names a calculation projection alias instead of a semantic measure.
    pub top_n_measure_proj: Option<String>,
    /// Position among the query's filters, so the WHERE clause order is
    /// the order the spec listed them in.
    pub ordinal: i64,
    /// The field reference as written in a spec; see `Projection::source_ref`.
    pub source_ref: Option<String>,
}

impl Filter {
    /// Whether the filter compares its field with another field.
    pub fn is_comparison(&self) -> bool {
        self.value_field.is_some()
    }
    /// Whether either side of this filter targets a projection alias.
    pub fn is_alias_filter(&self) -> bool {
        self.target_projection.is_some()
            || self.value_field.as_ref().is_some_and(|o| o.target_projection.is_some())
            || self.value_end_field.as_ref().is_some_and(|o| o.target_projection.is_some())
    }
    /// Whether this `top_n` filter uses partitioned / bottom-N / ties / calc-measure mode.
    pub fn is_extended_top_n(&self) -> bool {
        self.predicate == Predicate::TopN
            && (!self.partition_by.is_empty()
                || self.top_n_direction == Some(OrderBy::Asc)
                || self.top_n_with_ties
                || self.top_n_measure_proj.is_some())
    }
}

/// Deterministic stage of a projection when targeted by an alias filter,
/// walking `projection_refs` transitively so calculations over windowed
/// projections run at `FilterStage::PostWindow` (Stage 3).
pub fn projection_filter_stage_in(p: &Projection, projections: &[Projection], aggregates: &[&str]) -> FilterStage {
    fn is_windowed(p: &Projection, projections: &[Projection], aggregates: &[&str], visited: &mut Vec<String>) -> bool {
        if visited.contains(&p.reference) {
            return false;
        }
        visited.push(p.reference.clone());
        if p.decorators.iter().any(|d| d.kind == DecoratorKind::Window)
            || (p.is_calculation() && p.sql.as_deref().is_some_and(|s| crate::expr::analyze_aggregates(s, aggregates, "\"@exp\"").1))
        {
            return true;
        }
        for pref in &p.projection_refs {
            if let Some(peer) =
                projections.iter().find(|x| x.reference == *pref || x.alias.as_deref().is_some_and(|a| a.trim().eq_ignore_ascii_case(pref)))
            {
                if is_windowed(peer, projections, aggregates, visited) {
                    return true;
                }
            }
        }
        false
    }
    if is_windowed(p, projections, aggregates, &mut Vec::new()) {
        return FilterStage::PostWindow;
    }
    if p.is_measure_like() {
        FilterStage::PostAgg
    } else {
        FilterStage::PreAgg
    }
}

/// Deterministic stage of a projection when targeted by an alias filter.
pub fn projection_filter_stage(p: &Projection, aggregates: &[&str]) -> FilterStage {
    projection_filter_stage_in(p, &[], aggregates)
}

/// Deterministic stage of a single filter leaf.
pub fn filter_stage(f: &Filter, projections: &[Projection], aggregates: &[&str]) -> FilterStage {
    let lhs = if f.predicate == Predicate::TopN {
        FilterStage::PreAgg
    } else if let Some(pref) = &f.target_projection {
        projections
            .iter()
            .find(|p| p.reference == *pref)
            .map(|p| projection_filter_stage_in(p, projections, aggregates))
            .unwrap_or(FilterStage::PostAgg)
    } else if f.field_kind == Some(FieldKind::Measure) {
        FilterStage::PostAgg
    } else {
        FilterStage::PreAgg
    };
    let op_stage = |o: &Operand| -> FilterStage {
        if let Some(pref) = &o.target_projection {
            projections
                .iter()
                .find(|p| p.reference == *pref)
                .map(|p| projection_filter_stage_in(p, projections, aggregates))
                .unwrap_or(FilterStage::PostAgg)
        } else if o.field_kind == FieldKind::Measure {
            FilterStage::PostAgg
        } else {
            FilterStage::PreAgg
        }
    };
    let rhs1 = f.value_field.as_ref().map(op_stage).unwrap_or(FilterStage::PreAgg);
    let rhs2 = f.value_end_field.as_ref().map(op_stage).unwrap_or(FilterStage::PreAgg);
    lhs.max(rhs1).max(rhs2)
}

/// A field on the value side of a filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operand {
    pub field_uid: String,
    pub field_kind: FieldKind,
    /// When set, this operand targets the named projection alias (`Projection.reference`).
    pub target_projection: Option<String>,
}

/// A filter logic tree: `and`/`or` groups over filter refs.
#[derive(Debug, Clone, PartialEq)]
pub enum Tree {
    Group(String, Vec<Tree>),
    Leaf(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkMode {
    IncludeIn,
    ExcludeFrom,
    ExpandInner,
    ExpandLeft,
}

impl LinkMode {
    pub fn name(self) -> &'static str {
        match self {
            LinkMode::IncludeIn => "include_in",
            LinkMode::ExcludeFrom => "exclude_from",
            LinkMode::ExpandInner => "expand_inner",
            LinkMode::ExpandLeft => "expand_left",
        }
    }
    pub fn is_expanding(self) -> bool {
        matches!(self, LinkMode::ExpandInner | LinkMode::ExpandLeft)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// The queryable as a whole.
    Query,
    /// A projection of the queryable, by ref.
    Projection(String),
}

#[derive(Debug, Clone)]
pub struct Link {
    pub mode: LinkMode,
    pub target: LinkTarget,
    pub rank: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairDedupe {
    None,
    Neq,
    Lt,
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub reference: String,
    pub expanding: bool,
    pub name: Option<String>,
    pub limit: Option<i64>,
    pub db_settings: Attrs,
    pub hints: Vec<String>,
    pub filter_tree: Option<Tree>,
    pub projections: Vec<Projection>,
    pub filters: Vec<Filter>,
    pub links: Vec<Link>,
    pub pair_dedupe: PairDedupe,
    pub rank: i64,
}

#[derive(Debug, Clone)]
pub struct Query {
    /// Set by the planner when it plans a segment's population on its own;
    /// a query from a spec never is.
    pub population: bool,
    pub name: Option<String>,
    pub limit: Option<i64>,
    pub db_settings: Attrs,
    pub hints: Vec<String>,
    pub filter_tree: Option<Tree>,
    pub projections: Vec<Projection>,
    pub filters: Vec<Filter>,
    pub segments: Vec<Segment>,
    /// References that resolved to a field by near match rather than
    /// exactly; see [`crate::fuzzy`].
    pub corrections: Vec<crate::fuzzy::Correction>,
    /// Total levels: the same question with some dimensions dropped. See
    /// docs/totals.md.
    pub totals: Vec<Level>,
    /// Top-level `order_by` list decoupling sort priority from projection display order.
    pub order_by: Vec<QueryOrderBy>,
}

/// One total level: the dimension projections it keeps; the rest of the
/// query's dimensions are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Level {
    /// The kept projections' `reference`s, in projection order.
    pub keep: Vec<String>,
    /// The dimension projections the level drops, by `reference`.
    pub drop: Vec<String>,
    /// The kept projections as the spec names them (their display
    /// aliases), in the same order; what `to_spec` writes back.
    pub names: Vec<String>,
}

impl Query {
    /// A query the planner builds for itself out of another's parts.
    pub fn planner_sub(name: String) -> Self {
        Query {
            population: false,
            name: Some(name),
            limit: None,
            db_settings: Attrs::new(),
            hints: vec![],
            filter_tree: None,
            projections: vec![],
            filters: vec![],
            segments: vec![],
            corrections: vec![],
            totals: vec![],
            order_by: vec![],
        }
    }
}
