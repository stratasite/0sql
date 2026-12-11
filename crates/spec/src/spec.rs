//! The query spec, the service's input: fields by uid or name, decorators
//! by type, a flat or tree filter spec, calculations by alias and formula,
//! and segments by keys, measures and criteria. [`lower`] resolves it
//! against a universe into the typed [`Query`] the planner consumes;
//! [`Query::to_spec`] is the reverse, so what comes in and what is stored
//! are one shape.
//!
//! The vocabulary is strata's `Query::Spec`, kept so specs written for
//! strata plan here unchanged; the differences are that calculations
//! listed among the projections keep their place, `hidden` is honored, a
//! date projection is truncated only when the spec says so, `customize`
//! is a decorator type, and `limit`, `db_settings`, `hints` and a
//! segment's `pair_dedupe` are spec keys. Filters are plain: a caller who
//! lets viewers change a value resolves it before sending the spec. Hidden
//! fields resolve freely: hiding is a discovery concern, not a planning one.

use crate::expr::ParsedExpression;
use crate::query::*;
use crate::Attrs;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::LazyLock;
use zsql_dialect::Dialect;
use zsql_semantic::{DataType, Field, FieldKind, Predicate, SemanticModel};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No field answers to a reference.
    #[error("{0}")]
    NotFound(String),
    /// More than one field answers to a reference.
    #[error("{0}")]
    Ambiguous(String),
    /// A malformed spec: bad shape, unknown type, an unresolvable target.
    #[error("{0}")]
    Invalid(String),
    /// A well-formed spec holding a value that is not legal there: a blank
    /// alias, a decorator on the wrong kind of field, a non-numeric top-n.
    /// (The wording of these messages is still Rails'; see NOTES.md.)
    #[error("Validation failed: {0}")]
    RecordInvalid(String),
}

impl Error {
    /// The `class` an API error carries. Flat and 0sql's own, like the
    /// envelope classes beside it (`Unauthorized`, `ContextRequired`): what
    /// a caller switches on should not name the framework that happened to
    /// raise it first. `FieldNotFound` also stops reading like the 404
    /// `NotFound`, which is a different failure entirely.
    pub fn error_class(&self) -> &'static str {
        match self {
            Error::NotFound(_) => "FieldNotFound",
            Error::Ambiguous(_) => "FieldAmbiguous",
            Error::Invalid(_) => "InvalidSpec",
            Error::RecordInvalid(_) => "InvalidValue",
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

/// The dialect settings a query may change: how it is planned, not how
/// its SQL is spelt. A template such as `string_literal` or `quote`
/// renders security clauses, so a query that could rewrite one could
/// rewrite those.
pub const DB_SETTINGS: &[&str] = &[
    "final_pass_measure_join_type",
    "cross_universe_measure_filtering_strategy",
    "force_group_by",
    "greedy_apply_date_filters",
    "extend_ending_date_to_last_hour_of_day",
    "apply_advanced_filtering_on_array_projections",
    "supports_array_functions",
    "supports_common_table_expressions",
    "supports_sub_queries",
    "temp_table_type",
    "temp_table_prefix",
    "week_start_day",
    "default_week_start_day",
];

fn checked_db_settings(given: Option<&Attrs>) -> Result<Attrs> {
    let Some(given) = given else { return Ok(Attrs::new()) };
    for key in given.keys() {
        if !DB_SETTINGS.contains(&key.as_str()) {
            return Err(record_invalid(format!(
                "db_settings: {key} is not a setting a query may change (one of: {})",
                DB_SETTINGS.join(", ")
            )));
        }
    }
    Ok(given.clone())
}

fn record_invalid(msg: impl Into<String>) -> Error {
    Error::RecordInvalid(msg.into())
}

// ---------------------------------------------------------------- spec types

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<Value>,
    /// Row limit; 5000 when absent, as in Rails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default)]
    pub projections: Vec<ProjectionSpec>,
    /// Calculations kept apart from the projections; they follow them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calculations: Vec<ProjectionSpec>,
    /// An array (flat AND) or an `{and: [...]}`/`{or: [...]}` tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<SegmentSpec>,
    /// Visualization settings; carried, not planned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
    /// Per-query dialect overrides (`final_pass_measure_join_type`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_settings: Option<Attrs>,
    /// Table uids the resolver prefers to route through: the first key
    /// when it ranks the join routes, never a constraint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    /// Total levels: `[[], ["Region"]]` lists the dimension projections
    /// each level keeps (`[]` is the grand total), or `"rollup"` for every
    /// proper prefix of the dimension projections. See docs/totals.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<Value>,
    /// Optional top-level sort order decoupling sort priority from projection display order (§8.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_by: Vec<OrderBySpec>,
}

/// Top-level `order_by` entry: `{"field": "...", "dir": "asc"|"desc", "nulls": "first"|"last"}`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrderBySpec {
    pub field: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nulls: Option<String>,
}

impl Spec {
    pub fn from_value(v: Value) -> Result<Spec> {
        serde_json::from_value(v).map_err(|e| invalid(format!("malformed spec: {e}")))
    }

    pub fn from_json(text: &str) -> Result<Spec> {
        serde_json::from_str(text).map_err(|e| invalid(format!("malformed spec: {e}")))
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("spec serializes")
    }
}

/// A projection entry; with `calculation: true` (or listed under
/// `calculations`) it is a formula over the query's fields.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionSpec {
    /// A uid or a name, optionally suffixed `@d`/`@m`; Rails' serializer
    /// may also emit the field as an object with a `uid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    /// A name (`link`) or a mapping (`{type: link, href: ...}`); see
    /// `zsql_semantic::presentation`. `default` keeps the field's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_type: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decorators: Vec<DecoratorSpec>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub calculation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// A calculation's result type (decimal when absent). On a field
    /// projection Rails' serializer emits the output type; it is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    /// Projection-scoped dimension filters (same array or `{and/or}` tree
    /// accepted at query top-level). Requires an explicit `alias`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Value>,
    /// When true, `filters` replace query-level filters on the same field(s)
    /// rather than intersecting with them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub override_filters: bool,
    /// Explicit Level-of-Detail: `"row"`, `{"include": [...]}`, `{"exclude": [...]}`,
    /// or `{"fixed": [...]}` with optional `query_filters`. Requires an explicit `alias`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lod: Option<Value>,
    // Bookkeeping Rails' serializer emits and the spec never reads.
    #[serde(default, skip_serializing)]
    pub id: Option<Value>,
    #[serde(default, skip_serializing)]
    pub schema_type: Option<Value>,
    #[serde(default, skip_serializing)]
    pub ordinal: Option<Value>,
}

/// `{type: "truncate", grain: "month"}`: the type names the decorator, the
/// other keys are its attributes.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DecoratorSpec {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub attrs: Attrs,
}

/// A filter leaf. `value`/`value_end` are the spec's names; Rails'
/// serializer writes the column names `filter_value`/`filter_value_end`,
/// accepted as aliases.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilterLeafSpec {
    pub field: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_type: Option<String>,
    pub predicate: String,
    #[serde(default, alias = "filter_value", skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, alias = "filter_value_end", skip_serializing_if = "Option::is_none")]
    pub value_end: Option<Value>,
    /// For `top_n`: the ranking measure (a uid or a name), or absent to
    /// rank by row count. May also be written into the value as `"N:measure"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_n_measure: Option<Value>,
    /// A field to compare with instead of a value (a uid or a name, with
    /// an optional `@d`/`@m`): `Event Date > Sold Date`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_field: Option<Value>,
    /// `between`'s upper bound as a field, beside `value_field`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_end_field: Option<Value>,
    /// Partition dimensions for partitioned `top_n` (§8.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partition_by: Vec<Value>,
    /// Direction for `top_n` (`"desc"` default, `"asc"` for Bottom-N).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Whether `top_n` uses `RANK()` (`true`) instead of deterministic `ROW_NUMBER()` (`false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_ties: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `include` (default) or `exclude`; not for expanding segments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Dimensions identifying the population's members: the join grain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<Value>,
    /// Measures defining membership through their fact table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measures: Vec<Value>,
    /// Dimensions an expanding segment carries into the query.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expanding: Vec<ExpandingSpec>,
    /// Expanding segments: `inner` (default) or `left`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Value>,
    /// Measure projections (alias or field uid) the segment constrains;
    /// absent, it constrains the whole query.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apply_to: Vec<String>,
    /// Expanding segments: `neq` (default), `lt` or `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_dedupe: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExpandingSpec {
    pub field: Value,
    /// The carried column's name; `"<Field> (same <Key>)"` when absent.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// A parsed filter spec: a flat list, or a logic tree.
#[derive(Debug, Clone)]
pub enum FilterNodeSpec {
    Leaf(FilterLeafSpec),
    Group(String, Vec<FilterNodeSpec>),
}

/// Rails: an Array is a flat AND; a Hash with a `field` key is a leaf and a
/// Hash with an `and`/`or` key is a group.
pub fn parse_filters(v: &Value) -> Result<Option<FilterNodeSpec>> {
    match v {
        Value::Null => Ok(None),
        Value::Array(items) => {
            let leaves = items.iter().map(parse_filter_leaf).collect::<Result<Vec<_>>>()?;
            Ok(Some(FilterNodeSpec::Group("and".into(), leaves)))
        }
        Value::Object(_) => Ok(Some(parse_filter_node(v)?)),
        other => Err(invalid(format!("filters must be an array or a logic tree, got {other}"))),
    }
}

fn parse_filter_leaf(v: &Value) -> Result<FilterNodeSpec> {
    let m = v.as_object().ok_or_else(|| invalid(format!("a filter must be an object, got {v}")))?;
    if !m.contains_key("field") {
        return Err(invalid(
            "Filters here are a flat AND list — each entry must name a field; and:/or: groups are not supported \
             in this position. For membership through any of several facts (e.g. bought in store OR catalog), \
             list those measures in the segment's `measures` instead.",
        ));
    }
    let leaf: FilterLeafSpec = serde_json::from_value(v.clone()).map_err(|e| invalid(format!("malformed filter: {e}")))?;
    Ok(FilterNodeSpec::Leaf(leaf))
}

fn parse_filter_node(v: &Value) -> Result<FilterNodeSpec> {
    let m = v.as_object().ok_or_else(|| invalid(format!("a filter node must be an object, got {v}")))?;
    if m.contains_key("field") {
        return parse_filter_leaf(v);
    }
    let (op, kids) = m.iter().next().ok_or_else(|| invalid("an empty filter node"))?;
    if op != "and" && op != "or" {
        return Err(invalid(format!("a filter node needs a field or an and/or key, got {op}")));
    }
    let kids = kids.as_array().ok_or_else(|| invalid(format!("{op} must hold a list of filters")))?;
    Ok(FilterNodeSpec::Group(op.clone(), kids.iter().map(parse_filter_node).collect::<Result<Vec<_>>>()?))
}

// ------------------------------------------------------------------ resolver

/// Rails `Branch::Store#field_by_ref!`: the field a reference names in any
/// spelling the outside world writes. A uid or a name, matched without
/// regard to case; an `@d`/`@m` suffix (or the longer `@dim`, `@measure`)
/// or an explicit `kind` picks between a dimension and a measure that
/// share the spelling. Hidden fields resolve like any other.
pub fn resolve_field<'u>(semantic: &'u SemanticModel, reference: &str, kind: Option<&str>) -> Result<&'u Field> {
    let reference = reference.trim();
    let (base, suffix) = match reference.split_once('@') {
        Some((b, s)) => (b, Some(s)),
        None => (reference, None),
    };
    let kind = kind_hint(kind).or_else(|| kind_hint(suffix));
    let kinds: Vec<FieldKind> = match kind {
        Some(k) => vec![k],
        None => vec![FieldKind::Dimension, FieldKind::Measure],
    };
    let mut matches: Vec<&Field> = kinds.iter().filter_map(|k| semantic.field_by_uid(base, Some(*k))).collect();
    if matches.is_empty() {
        let wanted = base.trim().to_lowercase();
        matches = semantic.fields().iter().filter(|f| kinds.contains(&f.kind) && f.name.trim().to_lowercase() == wanted).collect();
    }
    // A synonym the modeler wrote resolves like the name itself.
    if matches.is_empty() {
        let wanted = base.trim().to_lowercase();
        matches = semantic
            .fields()
            .iter()
            .filter(|f| kinds.contains(&f.kind) && f.synonyms.iter().any(|s| s.trim().to_lowercase() == wanted))
            .collect();
    }
    match matches.len() {
        0 => Err(Error::NotFound(format!("No field named '{base}' in this model."))),
        1 => Ok(matches[0]),
        _ => Err(Error::Ambiguous(format!(
            "Field '{base}' is ambiguous — more than one field answers to it. Use {base}@d or {base}@m to pick the dimension or the measure."
        ))),
    }
}

/// Rails' type spellings: `Semantic::Dimension`, `dimension`, `d`, `dim`
/// (anything starting with a d) is a dimension; any other non-empty type
/// is a measure.
fn kind_hint(s: Option<&str>) -> Option<FieldKind> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    let last = s.rsplit([':', '@']).next().unwrap_or(s).trim().to_lowercase();
    if last.is_empty() {
        None
    } else if last.starts_with('d') {
        Some(FieldKind::Dimension)
    } else {
        Some(FieldKind::Measure)
    }
}

/// A field reference as a spec writes it: a string, or an object with a
/// `uid` (Rails serializes a filter's field that way).
fn ref_text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Object(m) => m
            .get("uid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| invalid(format!("a field reference must be a uid or a name, got {v}"))),
        other => Err(invalid(format!("a field reference must be a uid or a name, got {other}"))),
    }
}

// ------------------------------------------------------------------ lowering

struct Cx<'u> {
    semantic: &'u SemanticModel,
    reserved: Vec<String>,
    aggregates: Vec<String>,
    quote: String,
    corrections: std::cell::RefCell<Vec<crate::fuzzy::Correction>>,
}

impl<'u> Cx<'u> {
    /// [`resolve_field`], then the nearest field by trigram similarity when
    /// nothing answers exactly. A near match is recorded as a correction;
    /// an unclear one fails naming the closest fields.
    fn resolve(&self, reference: &str, kind: Option<&str>) -> Result<&'u Field> {
        match resolve_field(self.semantic, reference, kind) {
            Err(Error::NotFound(msg)) => {
                let (base, suffix) = reference.trim().split_once('@').map(|(b, s)| (b, Some(s))).unwrap_or((reference.trim(), None));
                let kinds: Vec<FieldKind> = match kind_hint(kind).or_else(|| kind_hint(suffix)) {
                    Some(k) => vec![k],
                    None => vec![FieldKind::Dimension, FieldKind::Measure],
                };
                let ranked = crate::fuzzy::suggest(self.semantic, base, &kinds);
                match crate::fuzzy::pick(&ranked) {
                    Some(best) => {
                        self.corrections.borrow_mut().push(crate::fuzzy::Correction {
                            term: base.trim().to_string(),
                            field_uid: best.field.uid.clone(),
                            field_name: best.field.name.clone(),
                            score: (best.score * 100.0).round() / 100.0,
                        });
                        Ok(best.field)
                    }
                    None => Err(Error::NotFound(format!("{msg}{}", crate::fuzzy::did_you_mean(&ranked)))),
                }
            }
            other => other,
        }
    }
}

/// Dialect reserved keywords and aggregate functions for a project: starts
/// from the supplied base `dialect` and extends with the extra lists of
/// every datasource adapter configured in `semantic`.
fn project_dialect_lists(semantic: &SemanticModel, dialect: &Dialect) -> (Vec<String>, Vec<String>, String) {
    static BUILTIN: LazyLock<zsql_dialect::Dialects> = LazyLock::new(zsql_dialect::Dialects::builtin);
    let mut reserved = dialect.reserved_keywords();
    let mut aggregates = dialect.aggregate_functions();
    let mut quotes: Vec<String> = Vec::new();
    let mut seen_adapters: Vec<&str> = Vec::new();
    for ds in &semantic.snapshot().datasources {
        let adapter = ds.adapter.as_str();
        if seen_adapters.contains(&adapter) {
            continue;
        }
        seen_adapters.push(adapter);
        if let Ok(d) = BUILTIN.get(adapter) {
            if let Ok(q) = d.str("quote") {
                if !quotes.iter().any(|x| x == q) {
                    quotes.push(q.to_string());
                }
            }
            for kw in d.reserved_keywords() {
                if !reserved.contains(&kw) {
                    reserved.push(kw);
                }
            }
            for agg in d.aggregate_functions() {
                if !aggregates.contains(&agg) {
                    aggregates.push(agg);
                }
            }
        }
    }
    let quote = if quotes.len() == 1 {
        quotes.remove(0)
    } else {
        dialect.str("quote").unwrap_or("\"@exp\"").to_string()
    };
    (reserved, aggregates, quote)
}

/// Lowers a spec into the typed query the planner consumes. `dialect` is
/// the base dialect (`Dialects::base`), extended with the reserved keywords
/// and aggregate functions of the project's datasource adapter(s).
pub fn lower(spec: &Spec, semantic: &SemanticModel, dialect: &Dialect) -> Result<Query> {
    let (reserved, aggregates, quote) = project_dialect_lists(semantic, dialect);
    let cx = Cx { semantic, reserved, aggregates, quote, corrections: Default::default() };

    // Projections in listed order, calculations in place, then the
    // separate calculations list. Lower field projections first, then
    // pre-validate calculations so every calculation sees all peer aliases
    // (order-independent, excluding self) before classifying `CalcKind`
    // in topological order.
    let entries: Vec<(&ProjectionSpec, bool)> =
        spec.projections.iter().map(|p| (p, p.calculation)).chain(spec.calculations.iter().map(|p| (p, true))).collect();
    let mut projections: Vec<Projection> = Vec::with_capacity(entries.len());
    for (i, (p, is_calc)) in entries.iter().enumerate() {
        if *is_calc {
            continue;
        }
        projections.push(lower_field_projection(&cx, p, format!("p{i}"), i as i64)?);
    }

    // Pre-parse calculations to obtain their aliases before resolving untyped
    // `[Name]` references against peers.
    struct PendingCalc<'p> {
        spec: &'p ProjectionSpec,
        reference: String,
        ordinal: i64,
        alias: String,
        sql: String,
        data_type: String,
        axis: String,
        parsed: ParsedExpression,
    }
    let mut pending: Vec<PendingCalc<'_>> = Vec::new();
    for (i, (p, is_calc)) in entries.iter().enumerate() {
        if !*is_calc {
            continue;
        }
        let alias = p.alias.as_deref().map(str::trim).filter(|a| !a.is_empty()).ok_or_else(|| record_invalid("Alias can't be blank"))?;
        let raw_sql = p
            .sql
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| record_invalid(format!("Sql can't be blank (calculation '{alias}')")))?;
        // Rails normalizes the brackets: `[ Name ]` is `[Name]`.
        static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\s+").unwrap());
        static CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+\]").unwrap());
        let sql = OPEN.replace_all(raw_sql, "[");
        let sql = CLOSE.replace_all(&sql, "]").into_owned();
        let data_type = p.data_type.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "decimal".into());
        if !CALC_DATA_TYPES.contains(&data_type.as_str()) {
            return Err(record_invalid(format!("Calculation data type is not included in the list ('{data_type}')")));
        }
        let axis = p.axis.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| "row".into());
        if !AXES.contains(&axis.as_str()) {
            return Err(invalid(format!("'{axis}' is not a projection axis (row, x, y, series, tip, pivot)")));
        }
        let parsed = ParsedExpression::parse(&sql, &cx.reserved, &cx.aggregates, &cx.quote);
        if !parsed.columns.is_empty() {
            return Err(record_invalid(format!("Sql columns like {} are not permitted in calculations.", parsed.columns.join(","))));
        }
        pending.push(PendingCalc {
            spec: p,
            reference: format!("p{i}"),
            ordinal: i as i64,
            alias: alias.to_string(),
            sql,
            data_type,
            axis,
            parsed,
        });
    }

    // Complete peer alias table: (reference, lower-cased display alias).
    let mut peer_aliases: Vec<(String, String)> = projections
        .iter()
        .map(|p| (p.reference.clone(), display_alias(&cx, p).trim().to_lowercase()))
        .collect();
    for c in &pending {
        peer_aliases.push((c.reference.clone(), c.alias.trim().to_lowercase()));
    }

    // Lower each calculation, resolving `[Name]` against all peers EXCEPT itself.
    let mut lowered_calcs: Vec<(Projection, bool, bool, bool)> = Vec::with_capacity(pending.len());
    for c in &pending {
        let proj = lower_calculation(&cx, c.spec, c.reference.clone(), c.ordinal, &c.alias, c.sql.clone(), c.data_type.clone(), c.axis.clone(), &c.parsed, &peer_aliases)?;
        let has_agg = c.parsed.has_aggregate_functions();
        let has_over = c.parsed.has_window_functions();
        let has_win = has_over
            || proj.decorators.iter().any(|d| matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize));
        lowered_calcs.push((proj, has_agg, has_win, has_over));
    }

    // Topological sort over calculation-to-calculation `projection_refs`,
    // refusing cycles `A -> B -> A`, then assign `CalcKind` transitively.
    let n_calcs = lowered_calcs.len();
    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); n_calcs];
    for i in 0..n_calcs {
        let my_ref = lowered_calcs[i].0.reference.as_str();
        for r in &lowered_calcs[i].0.projection_refs {
            let want = r.trim().to_lowercase();
            // Only treat as a calc dependency if the matching peer (excluding self) is a calculation.
            let matching_field = projections.iter().any(|p| display_alias(&cx, p).trim().to_lowercase() == want);
            if matching_field {
                continue;
            }
            if let Some(j) = lowered_calcs.iter().position(|(p, _, _, _)| p.reference != my_ref && p.alias.as_deref().map(|a| a.trim().to_lowercase()) == Some(want.clone())) {
                if !deps[i].contains(&j) {
                    deps[i].push(j);
                }
            }
        }
    }
    let mut state = vec![0u8; n_calcs]; // 0 = unvisited, 1 = visiting, 2 = done
    let mut stack: Vec<usize> = Vec::new();
    let mut topo: Vec<usize> = Vec::with_capacity(n_calcs);
    fn dfs_calc(
        u: usize,
        deps: &[Vec<usize>],
        calcs: &[(Projection, bool, bool, bool)],
        state: &mut [u8],
        stack: &mut Vec<usize>,
        topo: &mut Vec<usize>,
    ) -> Result<()> {
        state[u] = 1;
        stack.push(u);
        for &v in &deps[u] {
            if state[v] == 1 {
                let pos = stack.iter().position(|&x| x == v).unwrap_or(0);
                let mut cycle: Vec<String> = stack[pos..].iter().map(|&idx| calcs[idx].0.alias.clone().unwrap_or_default()).collect();
                cycle.push(calcs[v].0.alias.clone().unwrap_or_default());
                return Err(record_invalid(format!("Circular calculation reference: {}", cycle.join(" -> "))));
            }
            if state[v] == 0 {
                dfs_calc(v, deps, calcs, state, stack, topo)?;
            }
        }
        stack.pop();
        state[u] = 2;
        topo.push(u);
        Ok(())
    }
    for i in 0..n_calcs {
        if state[i] == 0 {
            dfs_calc(i, &deps, &lowered_calcs, &mut state, &mut stack, &mut topo)?;
        }
    }
    for i in topo {
        let (_, has_agg, has_win, has_over) = lowered_calcs[i];
        let kind = if has_agg {
            if let Some(lod) = &lowered_calcs[i].0.lod {
                if has_over && matches!(lod.kind, crate::LodKind::Row | crate::LodKind::Include(_) | crate::LodKind::Fixed(_)) {
                    return Err(record_invalid(format!(
                        "Calculation '{}' cannot combine explicit `lod` with a window OVER (...) expression",
                        lowered_calcs[i].0.alias.as_deref().unwrap_or("")
                    )));
                }
            }
            CalcKind::Aggregate
        } else {
            let reads_measure_field = !lowered_calcs[i].0.measure_refs.is_empty();
            let my_ref = lowered_calcs[i].0.reference.as_str();
            let reads_measure_peer = lowered_calcs[i].0.projection_refs.iter().any(|r| {
                let want = r.trim().to_lowercase();
                if let Some(fp) = projections.iter().find(|p| display_alias(&cx, p).trim().to_lowercase() == want) {
                    fp.is_measure_like()
                } else {
                    lowered_calcs
                        .iter()
                        .find(|(p, _, _, _)| p.reference != my_ref && p.alias.as_deref().map(|a| a.trim().to_lowercase()) == Some(want.clone()))
                        .map(|(p, _, _, _)| p.is_measure_like())
                        .unwrap_or(false)
                }
            });
            let c_alias = lowered_calcs[i].0.alias.as_deref().unwrap_or("");
            let has_dec_win = lowered_calcs[i].0.decorators.iter().any(|d| {
                matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize)
            });
            match lowered_calcs[i].0.lod.as_ref().map(|l| &l.kind) {
                Some(crate::LodKind::Row) => {
                    if has_over || has_dec_win {
                        return Err(record_invalid(format!(
                            "Calculation '{c_alias}' cannot combine lod: \"row\" with a window, contribute, or temporalize expression"
                        )));
                    }
                    CalcKind::Dimension
                }
                Some(crate::LodKind::Fixed(dims)) => {
                    if has_over || has_dec_win {
                        return Err(record_invalid(format!(
                            "Calculation '{c_alias}' cannot combine lod: fixed with a window, contribute, or temporalize expression"
                        )));
                    }
                    if dims.is_empty() {
                        if !(reads_measure_field || reads_measure_peer) {
                            return Err(record_invalid(format!(
                                "Calculation '{c_alias}' with lod: fixed [] must reference a measure"
                            )));
                        }
                        CalcKind::PostAgg
                    } else {
                        let all_fixed_projected = dims.iter().all(|ld| {
                            projections.iter().any(|p| {
                                !p.is_calculation()
                                    && p.field_kind == Some(FieldKind::Dimension)
                                    && p.field_uid.as_deref() == Some(ld.field_uid.as_str())
                                    && p.decorators.iter().map(Decorator::column_key).eq(ld.decorators.iter().map(Decorator::column_key))
                            })
                        });
                        let is_numeric_dt = matches!(
                            lowered_calcs[i].0.calculation_data_type.as_deref(),
                            None | Some("decimal" | "integer" | "bigint")
                        );
                        if all_fixed_projected && is_numeric_dt && (reads_measure_field || reads_measure_peer) {
                            CalcKind::PostAgg
                        } else {
                            CalcKind::Dimension
                        }
                    }
                }
                Some(crate::LodKind::Include(_)) => {
                    return Err(record_invalid(format!(
                        "Calculation '{c_alias}' with lod: include requires an aggregating expression (e.g. avg(...), sum(...)) to roll up to the query grain"
                    )));
                }
                Some(crate::LodKind::Exclude(_)) => {
                    if has_over {
                        return Err(record_invalid(format!(
                            "Calculation '{c_alias}' cannot combine lod: exclude with a window OVER (...) expression"
                        )));
                    }
                    if !(reads_measure_field || reads_measure_peer) {
                        return Err(record_invalid(format!(
                            "Calculation '{c_alias}' with lod: exclude must reference a measure"
                        )));
                    }
                    CalcKind::PostAgg
                }
                None => {
                    if has_win || reads_measure_field || reads_measure_peer {
                        CalcKind::PostAgg
                    } else {
                        CalcKind::Dimension
                    }
                }
            }
        };
        lowered_calcs[i].0.calc_kind = Some(kind);
    }

    for (calc, _, _, _) in lowered_calcs {
        if calc.is_filtered() && calc.calc_kind == Some(CalcKind::Dimension) {
            return Err(record_invalid(format!(
                "Projection filters on '{}' apply only to measures or measure calculations, not dimensions",
                calc.alias.as_deref().unwrap_or("")
            )));
        }
        let ord = calc.ordinal;
        let at = projections.iter().position(|q| q.ordinal > ord).unwrap_or(projections.len());
        projections.insert(at, calc);
    }

    // Rails `Decorator#cleanup_partition_and_order_by`, resolved rather
    // than pruned: a window's or contribution's partition and order refs
    // name projected dimensions, by uid, name or alias, and are rewritten
    // to the uid. One that names no projected dimension is an error, where
    // Rails dropped it and planned a different query without a word.
    let measures: Vec<(String, String, String)> = projections
        .iter()
        .filter(|p| p.is_measure_like())
        .map(|p| {
            let uid = p.field_uid.clone().unwrap_or_default().to_lowercase();
            let name = p
                .field_uid
                .as_deref()
                .and_then(|u| cx.semantic.field_by_uid(u, Some(FieldKind::Measure)))
                .map(|f| f.name.to_lowercase())
                .unwrap_or_default();
            (uid, name, display_alias(&cx, p).trim().to_lowercase())
        })
        .collect();
    let aggs_slice: Vec<&str> = cx.aggregates.iter().map(String::as_str).collect();
    let mut dim_uid_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for p in &projections {
        if !p.is_measure_like() && !p.is_expansion() {
            if let Some(u) = &p.field_uid {
                *dim_uid_counts.entry(u.clone()).or_insert(0) += 1;
            }
        }
    }
    let all_projs_info: Vec<(String, Option<String>, Option<String>, String, bool, bool)> = projections
        .iter()
        .map(|p| {
            let uid = p.field_uid.clone();
            let name = p
                .field_uid
                .as_deref()
                .and_then(|u| cx.semantic.field_by_uid(u, p.field_kind))
                .map(|f| f.name.to_lowercase());
            let alias = display_alias(&cx, p).trim().to_lowercase();
            let is_dim = !p.is_measure_like() && !p.is_expansion();
            let is_win = crate::projection_filter_stage_in(p, &projections, &aggs_slice) == crate::FilterStage::PostWindow;
            (p.reference.clone(), uid, name, alias, is_dim, is_win)
        })
        .collect();
    let owners: Vec<String> = projections.iter().map(|p| display_alias(&cx, p)).collect();
    for (p, owner) in projections.iter_mut().zip(owners) {
        let p_ref = p.reference.clone();
        for d in p.decorators.iter_mut() {
            let label = decorator_type_key(d.kind);
            let resolve_dim = |r: &str| -> Result<String> {
                let want = r.trim().to_lowercase();
                if let Some((pref, uid, _, _, _, _)) = all_projs_info.iter().find(|(_, uid, name, alias, is_dim, _)| {
                    *is_dim
                        && (*alias == want
                            || uid.as_deref().is_some_and(|u| u.to_lowercase() == want)
                            || name.as_deref() == Some(want.as_str()))
                }) {
                    if let Some(u) = uid {
                        if dim_uid_counts.get(u).copied().unwrap_or(0) <= 1 {
                            return Ok(u.clone());
                        }
                    }
                    return Ok(format!("proj:{pref}"));
                }
                if measures.iter().any(|(uid, name, alias)| (!uid.is_empty() && *uid == want) || *name == want || *alias == want) {
                    Err(record_invalid(format!(
                        "{label} on {owner}: '{}' is a measure; partition_refs only accepts projected dimensions",
                        r.trim()
                    )))
                } else {
                    Err(record_invalid(format!(
                        "{label} on {owner}: '{}' is not a projected dimension; partition refs name a dimension the query projects",
                        r.trim()
                    )))
                }
            };
            // Window `order_by` accepts ANY projected non-windowed column (dimension, measure, or calculation alias, §8.3).
            let resolve_window_order = |r: &str| -> Result<String> {
                let want = r.trim().to_lowercase();
                let check_target = |pref: &str, uid: &Option<String>, is_dim: bool, is_win: bool| -> Result<String> {
                    if pref == p_ref || is_win {
                        return Err(record_invalid(format!(
                            "{label} on {owner}: window order_by cannot reference itself or another windowed projection ('{}')",
                            r.trim()
                        )));
                    }
                    if is_dim {
                        if let Some(u) = uid {
                            if dim_uid_counts.get(u).copied().unwrap_or(0) <= 1 {
                                return Ok(u.clone());
                            }
                        }
                    }
                    Ok(format!("proj:{pref}"))
                };
                // 1. Exact alias match (prefer non-self / non-windowed when multiple projections share an alias)
                if let Some((pref, uid, _, _, is_dim, is_win)) = all_projs_info
                    .iter()
                    .find(|(pref, _, _, alias, _, is_win)| *alias == want && *pref != p_ref && !*is_win)
                    .or_else(|| all_projs_info.iter().find(|(_, _, _, alias, _, _)| *alias == want))
                {
                    return check_target(pref, uid, *is_dim, *is_win);
                }
                // 2. Dimension uid/name match
                if let Some((pref, uid, _, _, is_dim, is_win)) = all_projs_info.iter().find(|(_, uid, name, _, is_dim, _)| {
                    *is_dim
                        && (uid.as_deref().is_some_and(|u| u.to_lowercase() == want)
                            || name.as_deref() == Some(want.as_str()))
                }) {
                    return check_target(pref, uid, *is_dim, *is_win);
                }
                // 3. Measure/other uid/name match (skip self / windowed projections first)
                if let Some((pref, uid, _, _, is_dim, is_win)) = all_projs_info
                    .iter()
                    .find(|(pref, uid, name, _, _, is_win)| {
                        *pref != p_ref
                            && !*is_win
                            && (uid.as_deref().is_some_and(|u| u.to_lowercase() == want)
                                || name.as_deref() == Some(want.as_str()))
                    })
                    .or_else(|| {
                        all_projs_info.iter().find(|(_, uid, name, _, _, _)| {
                            uid.as_deref().is_some_and(|u| u.to_lowercase() == want)
                                || name.as_deref() == Some(want.as_str())
                        })
                    })
                {
                    return check_target(pref, uid, *is_dim, *is_win);
                }
                Err(record_invalid(format!(
                    "{label} on {owner}: '{}' is not a projected column; window order_by names a column the query projects",
                    r.trim()
                )))
            };
            if let Some(Value::Array(refs)) = d.attrs.get_mut("partition_refs") {
                let mut resolved = Vec::with_capacity(refs.len());
                for r in refs.iter() {
                    match r {
                        Value::String(s) if s == "-1" => resolved.push(r.clone()),
                        Value::Number(n) if n.as_i64() == Some(-1) => resolved.push(r.clone()),
                        Value::String(s) => resolved.push(Value::String(resolve_dim(s)?)),
                        other => {
                            return Err(invalid(format!("{label} on {owner}: partition_refs holds {other}, not a dimension reference")))
                        }
                    }
                }
                *refs = resolved;
            }
            match d.attrs.get_mut("order_by") {
                Some(Value::Object(order)) => {
                    let mut resolved = serde_json::Map::new();
                    for (k, v) in order.iter() {
                        let key = if k == "-1" {
                            k.clone()
                        } else if d.kind == DecoratorKind::Window {
                            resolve_window_order(k)?
                        } else {
                            resolve_dim(k)?
                        };
                        let dir_s = v
                            .as_str()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .unwrap_or_default();
                        let dir = match dir_s.as_str() {
                            "asc" => "asc",
                            "desc" => "desc",
                            other => {
                                return Err(invalid(format!(
                                    "{label} on {owner}: unknown order_by direction '{other}' (use asc or desc)"
                                )))
                            }
                        };
                        resolved.insert(key, Value::String(dir.into()));
                    }
                    *order = resolved;
                }
                Some(Value::Array(items)) if d.kind == DecoratorKind::Window => {
                    let mut resolved = Vec::with_capacity(items.len());
                    for item in items.iter() {
                        let obj = item.as_object().ok_or_else(|| {
                            invalid(format!("{label} on {owner}: window order_by array entries must be objects with `field`"))
                        })?;
                        for k in obj.keys() {
                            if !matches!(k.as_str(), "field" | "dir" | "nulls") {
                                return Err(invalid(format!(
                                    "{label} on {owner}: unknown window order_by key '{k}' (expected field, dir, nulls)"
                                )));
                            }
                        }
                        let field_val = obj.get("field").ok_or_else(|| {
                            invalid(format!("{label} on {owner}: window order_by entry missing `field`"))
                        })?;
                        let ftext = ref_text(field_val)?;
                        let target = if ftext == "-1" { "-1".to_string() } else { resolve_window_order(&ftext)? };
                        let dir = match obj.get("dir").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                            None | Some("") | Some("asc") => "asc",
                            Some("desc") => "desc",
                            Some(other) => {
                                return Err(invalid(format!("{label} on {owner}: unknown order_by dir '{other}' (use asc or desc)")))
                            }
                        };
                        let mut out_obj = serde_json::Map::new();
                        out_obj.insert("field".into(), Value::String(target));
                        out_obj.insert("dir".into(), Value::String(dir.into()));
                        if let Some(nulls_v) = obj.get("nulls").filter(|v| !v.is_null()) {
                            let ns = nulls_v.as_str().map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
                            if ns != "first" && ns != "last" {
                                return Err(invalid(format!("{label} on {owner}: unknown nulls '{ns}' (use first or last)")));
                            }
                            out_obj.insert("nulls".into(), Value::String(ns));
                        }
                        resolved.push(Value::Object(out_obj));
                    }
                    *items = resolved;
                }
                None | Some(Value::Null) => {}
                Some(other) => {
                    return Err(invalid(format!("{label} on {owner}: order_by must be an array of {{field, dir, nulls}} or an object map, got {other}")));
                }
            }
        }
    }

    let (filters, filter_tree) = lower_filters(&cx, spec.filters.as_ref(), "", Some(&projections))?;
    validate_filter_tree_stages(&cx, &projections, &filters, filter_tree.as_ref())?;

    // Validate `override_filters: true` and `lod` against projected dimensions & query filters.
    validate_lods(&cx, &projections, &filters, filter_tree.as_ref())?;
    if let Some(tree) = &filter_tree {
        for p in projections.iter().filter(|p| p.override_filters) {
            let p_alias = display_alias(&cx, p);
            for pf in &p.filters {
                let pf_uids: Vec<&str> = std::iter::once(pf.field_uid.as_str())
                    .chain(pf.value_field.as_ref().map(|o| o.field_uid.as_str()))
                    .chain(pf.value_end_field.as_ref().map(|o| o.field_uid.as_str()))
                    .collect();
                for uid in pf_uids {
                    if field_in_or_branch(tree, &filters, uid) {
                        let fname = cx
                            .semantic
                            .field_by_uid(uid, Some(FieldKind::Dimension))
                            .map(|f| f.name.as_str())
                            .unwrap_or(uid);
                        return Err(record_invalid(format!(
                            "override_filters on '{p_alias}' cannot override '{fname}' because '{fname}' appears inside an OR branch of the query's filters"
                        )));
                    }
                }
            }
        }
    }

    let mut segments = Vec::new();
    for (i, s) in spec.segments.iter().enumerate() {
        segments.push(lower_segment(&cx, s, i, &mut projections)?);
    }
    // After the segments: an expanding one adds the columns it carries.
    present(&cx, &mut projections)?;
    let totals = lower_totals(&cx, spec.totals.as_ref(), &projections, &segments)?;
    let order_by = lower_query_order_by(&cx, &spec.order_by, &projections)?;

    Ok(Query {
        corrections: cx.corrections.take(),
        population: false,
        name: spec.name.clone(),
        // No default: a limit the caller did not ask for is not ours to
        // invent, and the server emits one only when it is here.
        limit: spec.limit,
        db_settings: checked_db_settings(spec.db_settings.as_ref())?,
        hints: spec.hints.clone(),
        filter_tree,
        projections,
        filters,
        segments,
        totals,
        order_by,
    })
}

/// The most levels a query may ask for: each is a statement of its own.
pub const MAX_TOTAL_LEVELS: usize = 8;

/// A projection a total level can keep or drop: a dimension field, or a
/// `CalcKind::Dimension` calculation.
fn is_level_dimension(p: &Projection) -> bool {
    if p.is_expansion() || p.is_static {
        return false;
    }
    if p.is_calculation() {
        p.calc_kind == Some(CalcKind::Dimension)
    } else {
        p.field_kind == Some(FieldKind::Dimension)
    }
}

/// `totals`: lists of kept dimension projections, or `"rollup"`.
fn lower_totals(cx: &Cx, spec: Option<&Value>, projections: &[Projection], segments: &[Segment]) -> Result<Vec<Level>> {
    let Some(spec) = spec.filter(|v| !v.is_null()) else { return Ok(vec![]) };
    if segments.iter().any(|s| s.expanding) {
        return Err(invalid("totals: a query with an expanding segment has no totals yet; its carried columns cannot be named by a level"));
    }
    let dims: Vec<&Projection> = projections.iter().filter(|p| is_level_dimension(p)).collect();
    if dims.is_empty() {
        return Err(invalid("totals: the query projects no dimensions, so it is its own grand total"));
    }
    let kept: Vec<Vec<&Projection>> = match spec {
        Value::String(s) if s.trim().eq_ignore_ascii_case("rollup") => (0..dims.len()).rev().map(|n| dims[..n].to_vec()).collect(),
        Value::String(s) => return Err(invalid(format!("totals: '{s}' is not a totals form; write \"rollup\" or a list of levels"))),
        Value::Array(levels) => {
            let mut out = Vec::with_capacity(levels.len());
            for level in levels {
                let Value::Array(names) = level else {
                    return Err(invalid(format!(
                        "totals: each level is a list of the dimensions it keeps, not {level}; [] is the grand total"
                    )));
                };
                let mut keep: Vec<&Projection> = Vec::with_capacity(names.len());
                for name in names {
                    let Value::String(name) = name else {
                        return Err(invalid(format!("totals: a level names dimensions by alias or field, not {name}")));
                    };
                    let p = level_dimension(cx, projections, &dims, name)?;
                    if keep.iter().any(|k| k.reference == p.reference) {
                        return Err(invalid(format!("totals: a level names '{}' twice", name.trim())));
                    }
                    keep.push(p);
                }
                // Projection order, whatever order the level listed them in.
                keep.sort_by_key(|p| dims.iter().position(|d| d.reference == p.reference));
                out.push(keep);
            }
            out
        }
        other => return Err(invalid(format!("totals: expected a list of levels or \"rollup\", not {other}"))),
    };
    if kept.is_empty() {
        return Err(invalid("totals: no levels; leave totals out for none"));
    }
    if kept.len() > MAX_TOTAL_LEVELS {
        return Err(invalid(format!(
            "totals: {} levels asked for; a query may have at most {MAX_TOTAL_LEVELS}, each one a statement of its own",
            kept.len()
        )));
    }
    let mut levels: Vec<Level> = Vec::with_capacity(kept.len());
    for keep in kept {
        let names: Vec<String> = keep.iter().map(|p| display_alias(cx, p)).collect();
        if keep.len() == dims.len() {
            return Err(invalid(format!(
                "totals: the level [{}] keeps every dimension, so it is the query itself; a level drops at least one",
                names.join(", ")
            )));
        }
        let level = Level {
            keep: keep.iter().map(|p| p.reference.clone()).collect(),
            drop: dims.iter().filter(|d| !keep.iter().any(|k| k.reference == d.reference)).map(|d| d.reference.clone()).collect(),
            names,
        };
        if levels.contains(&level) {
            return Err(invalid(format!("totals: the level [{}] is listed twice", level.names.join(", "))));
        }
        // A kept calculated dimension may not read a projection the level drops.
        for p in &keep {
            for r in &p.projection_refs {
                let read = projections.iter().find(|q| alias_matches(cx, q, r));
                if let Some(q) =
                    read.filter(|q| dims.iter().any(|d| d.reference == q.reference) && !keep.iter().any(|k| k.reference == q.reference))
                {
                    return Err(invalid(format!(
                        "totals: the level [{}] keeps {} but drops {}, which it reads; keep both or neither",
                        level.names.join(", "),
                        display_alias(cx, p),
                        display_alias(cx, q)
                    )));
                }
            }
        }
        levels.push(level);
    }
    Ok(levels)
}

/// A level's reference to a dimension projection: by alias first, then by
/// field, as `apply_to` resolves a measure.
fn level_dimension<'p>(cx: &Cx, projections: &'p [Projection], dims: &[&'p Projection], reference: &str) -> Result<&'p Projection> {
    if reference.trim().is_empty() {
        return Err(invalid("totals: a level names dimensions with non-empty strings"));
    }
    let mut matches: Vec<&Projection> = dims.iter().copied().filter(|p| alias_matches(cx, p, reference)).collect();
    if matches.is_empty() {
        if let Ok(f) = resolve_field(cx.semantic, reference, Some("dimension")) {
            matches = dims.iter().copied().filter(|p| !p.is_calculation() && p.field_uid.as_deref() == Some(f.uid.as_str())).collect();
        }
    }
    match matches.len() {
        1 => Ok(matches[0]),
        0 => {
            let names: Vec<String> = dims.iter().map(|p| display_alias(cx, p)).collect();
            let measure = projections.iter().any(|p| !dims.iter().any(|d| d.reference == p.reference) && alias_matches(cx, p, reference));
            let what = if measure { "is a measure; a level keeps dimensions" } else { "is not a dimension the query projects" };
            Err(invalid(format!("totals: '{}' {what} (dimensions: {})", reference.trim(), names.join(", "))))
        }
        _ => Err(invalid(format!(
            "totals: '{}' matches more than one projection; set an alias on the one to keep and use it",
            reference.trim()
        ))),
    }
}

const AXES: [&str; 6] = ["row", "x", "y", "series", "tip", "pivot"];

fn lower_field_projection(cx: &Cx, p: &ProjectionSpec, reference: String, ordinal: i64) -> Result<Projection> {
    let source = p.field.as_ref().map(ref_text).transpose()?.ok_or_else(|| invalid(format!("projection {} needs a field", ordinal + 1)))?;
    let field = cx.resolve(&source, p.field_type.as_deref())?;
    let axis = p.axis.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| "row".into());
    if !AXES.contains(&axis.as_str()) {
        return Err(invalid(format!("'{axis}' is not a projection axis (row, x, y, series, tip, pivot)")));
    }
    if axis == "tip" && field.kind == FieldKind::Dimension {
        return Err(record_invalid("Axis the tooltip holds measures only"));
    }
    let order_by = lower_order_by(p.order_by.as_deref())?;

    // A date projection without a truncate decorator is the raw column.
    // (Rails' UI path adds a month truncator on creation; the spec is
    // explicit instead, so what is written is what is planned.)
    let mut decorators: Vec<Decorator> = Vec::new();
    for d in &p.decorators {
        let dec = lower_decorator(d, Some(field), &source)?;
        match decorators.iter_mut().find(|e| e.kind == dec.kind) {
            Some(existing) => existing.attrs.extend(dec.attrs),
            None => decorators.push(dec),
        }
    }

    let alias = p.alias.as_deref().map(str::trim).filter(|a| !a.is_empty()).map(str::to_string);
    let (proj_filters, proj_filter_tree) = lower_projection_filters(
        cx,
        p.filters.as_ref(),
        p.override_filters,
        alias.as_deref(),
        &reference,
        Some(field.kind),
    )?;
    let lod = lower_lod(cx, p.lod.as_ref(), alias.as_deref(), Some(field.kind))?;

    let projection = Projection {
        reference,
        kind: ProjectionKind::Field,
        field_uid: Some(field.uid.clone()),
        field_kind: Some(field.kind),
        alias,
        ordinal: Some(ordinal),
        axis,
        hidden: p.hidden.unwrap_or(false),
        order_by,
        sql: None,
        calc_kind: None,
        calculation_data_type: None,
        dimension_refs: vec![],
        measure_refs: vec![],
        projection_refs: vec![],
        format: p.format.clone().filter(|v| !v.is_null()),
        display_type: p.display_type.clone().filter(|v| !v.is_null()),
        decorators,
        parent: None,
        is_static: false,
        filters: proj_filters,
        filter_tree: proj_filter_tree,
        override_filters: p.override_filters,
        lod,
        source_ref: Some(source),
    };
    Ok(projection)
}

const CALC_DATA_TYPES: [&str; 8] = ["string", "integer", "decimal", "date", "date_time", "boolean", "bigint", "binary"];

#[allow(clippy::too_many_arguments)]
fn lower_calculation(
    cx: &Cx,
    p: &ProjectionSpec,
    reference: String,
    ordinal: i64,
    alias: &str,
    mut sql: String,
    data_type: String,
    axis: String,
    parsed: &ParsedExpression,
    peer_aliases: &[(String, String)],
) -> Result<Projection> {
    // `[Name]@m` and `[Name]@d` name fields; one that misses resolves by
    // near match, and the formula is rewritten to the field's name since
    // the planner substitutes references by name.
    let mut measure_refs = Vec::new();
    for name in &parsed.measure_refs {
        let f = match cx.semantic.field_by_name(name, FieldKind::Measure) {
            Some(f) => f,
            None => {
                let f = cx.resolve(name, Some("measure")).map_err(|e| {
                    record_invalid(format!("Measure refs could not find measure named: {name}.{}", did_you_mean_suffix(&e)))
                })?;
                sql = rename_ref(&sql, name, &f.name);
                f
            }
        };
        measure_refs.push(f.uid.clone());
    }
    let mut dimension_refs = Vec::new();
    for name in &parsed.dimension_refs {
        let f = match cx.semantic.field_by_name(name, FieldKind::Dimension) {
            Some(f) => f,
            None => {
                let f = cx.resolve(name, Some("dimension")).map_err(|e| {
                    record_invalid(format!("Dimension refs could not find dimension named: {name}.{}", did_you_mean_suffix(&e)))
                })?;
                sql = rename_ref(&sql, name, &f.name);
                f
            }
        };
        dimension_refs.push(f.uid.clone());
    }
    // `[Name]` with no suffix: any OTHER projection of this query first
    // (never self — so `alias: "Net Paid", sql: "[Net Paid] * 1.1"` binds to
    // a peer or the model field), then a semantic field. `@d`/`@m` reaches
    // past any projection alias to the model field.
    let mut projection_refs = Vec::new();
    for name in &parsed.field_refs {
        let want = name.trim().to_lowercase();
        if peer_aliases.iter().any(|(pref, palias)| pref != &reference && *palias == want) {
            // The parser lower-cases the formula, so the reference is lower-case.
            projection_refs.push(name.clone());
            continue;
        }
        let dim = cx.semantic.field_by_name(name, FieldKind::Dimension);
        let msr = cx.semantic.field_by_name(name, FieldKind::Measure);
        // A name belongs to at most one dimension and at most one
        // measure, so the only ambiguity is a name that is both.
        match (dim, msr) {
            (Some(d), Some(_)) => {
                // The parser lower-cases the formula, so the name is
                // echoed back from the field, not from the reference.
                let n = &d.name;
                return Err(record_invalid(format!(
                    "Sql [{n}] is both a dimension and a measure. Write [{n}]@d or [{n}]@m to say which."
                )));
            }
            (Some(f), None) => {
                sql = rename_ref(&sql, name, &f.name);
                dimension_refs.push(f.uid.clone());
            }
            (None, Some(f)) => {
                sql = rename_ref(&sql, name, &f.name);
                measure_refs.push(f.uid.clone());
            }
            (None, None) => {
                return Err(record_invalid(format!(
                    "Sql could not find a projection or a field named {name}. If you meant a measure or a dimension you can say so with @m or @d: [My Measure]@m"
                )))
            }
        }
    }

    let mut decorators = Vec::new();
    for d in &p.decorators {
        decorators.push(lower_decorator(d, None, alias)?);
    }

    let (proj_filters, proj_filter_tree) = lower_projection_filters(
        cx,
        p.filters.as_ref(),
        p.override_filters,
        Some(alias),
        &reference,
        None,
    )?;
    let explicit_alias = p.alias.as_deref().map(str::trim).filter(|a| !a.is_empty());
    let lod = lower_lod(cx, p.lod.as_ref(), explicit_alias, None)?;

    Ok(Projection {
        reference,
        kind: ProjectionKind::Calculation,
        field_uid: None,
        field_kind: None,
        alias: Some(alias.to_string()),
        ordinal: Some(ordinal),
        axis,
        hidden: p.hidden.unwrap_or(false),
        order_by: lower_order_by(p.order_by.as_deref())?,
        sql: Some(sql),
        calc_kind: None,
        calculation_data_type: Some(data_type),
        dimension_refs,
        measure_refs,
        projection_refs,
        format: p.format.clone().filter(|v| !v.is_null()),
        display_type: p.display_type.clone().filter(|v| !v.is_null()),
        decorators,
        parent: None,
        is_static: false,
        filters: proj_filters,
        filter_tree: proj_filter_tree,
        override_filters: p.override_filters,
        lod,
        source_ref: None,
    })
}

fn lower_order_by(s: Option<&str>) -> Result<Option<OrderBy>> {
    match s.map(|s| s.trim().to_lowercase()).as_deref() {
        None | Some("") => Ok(None),
        Some("asc") => Ok(Some(OrderBy::Asc)),
        Some("desc") => Ok(Some(OrderBy::Desc)),
        Some(o) => Err(invalid(format!("'{o}' is not an order_by (asc, desc)"))),
    }
}

// ---- decorators

const GRAINS: [&str; 10] = ["raw", "millisecond", "second", "minute", "hour", "day", "week", "month", "quarter", "year"];
const EXTRACTS: [&str; 12] = [
    "minute",
    "hour",
    "day_of_month",
    "day_of_week",
    "day_of_year",
    "week_of_year",
    "month",
    "quarter",
    "year",
    "day_name",
    "month_name",
    "year_month",
];
const WINDOW_FUNCTIONS: [&str; 15] = [
    "avg",
    "sum",
    "min",
    "max",
    "count",
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
];
const TRANSFORMS: [&str; 5] = ["year_over_year", "quarter_over_quarter", "month_over_month", "week_over_week", "day_over_day"];
/// `["a", "b", "c"]` read out as `a, b or c`: what an unknown enum value's
/// message offers in place of the value it got.
fn one_of(allowed: &[&str]) -> String {
    match allowed.split_last() {
        Some((last, [])) => (*last).to_string(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// Bookkeeping columns Rails' serializer emits on a decorator.
const DECORATOR_NOISE: [&str; 8] =
    ["id", "projection_id", "prompt", "share_full_result_set_with_ai", "created_at", "updated_at", "created_by_id", "updated_by_id"];

fn decorator_class(kind: DecoratorKind) -> &'static str {
    match kind {
        DecoratorKind::Truncate => "Query::Decorators::DateTruncator",
        DecoratorKind::Extract => "Query::Decorators::DateExtractor",
        DecoratorKind::Window => "Query::Decorators::Windower",
        DecoratorKind::Contribute => "Query::Decorators::Contributor",
        DecoratorKind::Temporalize => "Query::Decorators::Temporalizer",
        DecoratorKind::Customize => "Query::Decorators::Customizer",
    }
}

pub fn decorator_type_key(kind: DecoratorKind) -> &'static str {
    match kind {
        DecoratorKind::Truncate => "truncate",
        DecoratorKind::Extract => "extract",
        DecoratorKind::Window => "window",
        DecoratorKind::Contribute => "contribute",
        DecoratorKind::Temporalize => "temporalize",
        DecoratorKind::Customize => "customize",
    }
}

fn decorator_kind(name: &str) -> Result<DecoratorKind> {
    Ok(match name.trim() {
        "truncate" | "Query::Decorators::DateTruncator" => DecoratorKind::Truncate,
        "extract" | "Query::Decorators::DateExtractor" => DecoratorKind::Extract,
        "window" | "Query::Decorators::Windower" => DecoratorKind::Window,
        "contribute" | "Query::Decorators::Contributor" => DecoratorKind::Contribute,
        "temporalize" | "Query::Decorators::Temporalizer" => DecoratorKind::Temporalize,
        "customize" | "custom" | "Query::Decorators::Customizer" => DecoratorKind::Customize,
        other => return Err(invalid(format!("Unknown decorator type: {other}"))),
    })
}

/// The decorator row as Rails stores it: every column at its default, so
/// a lowered decorator carries the same attribute set as a loaded one and
/// column identities agree.
pub fn decorator_defaults(kind: DecoratorKind) -> Attrs {
    let mut a = Attrs::new();
    a.insert("abbreviate".into(), json!(true));
    a.insert("buckets".into(), json!(4));
    a.insert("custom_sql".into(), Value::Null);
    a.insert("extract".into(), Value::Null);
    a.insert("frame".into(), Value::Null);
    a.insert("function".into(), Value::Null);
    a.insert("grain".into(), Value::Null);
    a.insert("ignore_partition_filters".into(), json!(true));
    a.insert("mode".into(), Value::Null);
    a.insert("offset".into(), json!(0));
    a.insert("order_by".into(), if kind == DecoratorKind::Window { json!({"-1": "asc"}) } else { Value::Null });
    a.insert("partition_refs".into(), Value::Null);
    a.insert("percent_change".into(), Value::Null);
    a.insert("prompt".into(), Value::Null);
    a.insert("share_full_result_set_with_ai".into(), Value::Null);
    a.insert("size".into(), json!(7));
    a.insert("transform".into(), Value::Null);
    a.insert("type".into(), json!(decorator_class(kind)));
    a
}

fn lower_decorator(d: &DecoratorSpec, field: Option<&Field>, owner: &str) -> Result<Decorator> {
    let kind = decorator_kind(&d.kind)?;
    let mut attrs = decorator_defaults(kind);
    for (k, v) in &d.attrs {
        if DECORATOR_NOISE.contains(&k.as_str()) || k == "type" {
            continue;
        }
        if !attrs.contains_key(k) {
            return Err(invalid(format!("unknown attribute '{k}' on the {} decorator of {owner}", d.kind)));
        }
        attrs.insert(k.clone(), v.clone());
    }
    let label = d.kind.as_str();
    // Absent is the caller's `ok_or_else`; set but not in `allowed` is this
    // error, which names the value it got and every value that would do.
    let choice = |key: &str, allowed: &[&str]| -> Result<Option<String>> {
        match attrs.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if allowed.contains(&s.to_lowercase().as_str()) => Ok(Some(s.to_lowercase())),
            Some(other) => Err(record_invalid(format!("unknown {key} {other}; use {} ({label} on {owner})", one_of(allowed)))),
        }
    };
    if let Some(f) = field {
        let dimension_only = matches!(kind, DecoratorKind::Truncate | DecoratorKind::Extract | DecoratorKind::Customize);
        if dimension_only && f.kind != FieldKind::Dimension {
            return Err(record_invalid(format!("{label} can only be applied to dimensions ({owner})")));
        }
        if !dimension_only && f.kind != FieldKind::Measure {
            return Err(record_invalid(format!("{label} can only be applied to measures ({owner})")));
        }
        if kind == DecoratorKind::Truncate && !f.is_date() {
            return Err(record_invalid(format!("only date/datetime types can be date truncated ({owner})")));
        }
        if kind == DecoratorKind::Extract && !f.is_date() {
            return Err(record_invalid(format!("only date/datetime types can be date extracted ({owner})")));
        }
    }
    match kind {
        DecoratorKind::Truncate => {
            let grain = choice("grain", &GRAINS)?.ok_or_else(|| record_invalid(format!("Grain must be set ({owner})")))?;
            attrs.insert("grain".into(), json!(grain));
        }
        DecoratorKind::Extract => {
            let e = choice("extract", &EXTRACTS)?.ok_or_else(|| record_invalid(format!("Extract must be set ({owner})")))?;
            attrs.insert("extract".into(), json!(e));
        }
        DecoratorKind::Window => {
            let mode = choice("mode", &["moving", "running"])?
                .ok_or_else(|| record_invalid(format!("Mode must be moving or running ({owner})")))?;
            let func = choice("function", &WINDOW_FUNCTIONS)?
                .ok_or_else(|| record_invalid(format!("Function must be a valid window function ({owner})")))?;
            attrs.insert("mode".into(), json!(mode));
            attrs.insert("function".into(), json!(func));
            // A rank says nothing of order: it ranks the value it decorates,
            // descending. The row default `{"-1": "asc"}` would order it by
            // the query's date instead, so every member of a period ties.
            // Empty rather than null, so the spec written back keeps it.
            const RANKS: [&str; 6] = ["rank", "dense_rank", "row_number", "percent_rank", "cume_dist", "ntile"];
            if RANKS.contains(&func.as_str()) && !d.attrs.contains_key("order_by") {
                attrs.insert("order_by".into(), json!({}));
            }
            for (key, needed) in
                [("size", mode == "moving"), ("offset", matches!(func.as_str(), "lag" | "lead")), ("buckets", func == "ntile")]
            {
                let n = attrs.get(key).and_then(Value::as_i64);
                if needed && n.is_none_or(|n| n < 1) {
                    return Err(record_invalid(format!("{key} must be greater than or equal to 1 ({owner})")));
                }
            }
            if let Some(frame) = attrs.get("frame").filter(|v| !v.is_null()) {
                validate_window_frame(frame, &func, owner)?;
            }
        }
        DecoratorKind::Temporalize => {
            let t =
                choice("transform", &TRANSFORMS)?.ok_or_else(|| record_invalid(format!("Transform invalid transform type ({owner})")))?;
            attrs.insert("transform".into(), json!(t));
        }
        // Not in Rails' spec vocabulary (its DECORATOR_MAP has no customize
        // key), accepted here so a stored Customizer can serialize and re-apply.
        DecoratorKind::Customize => {
            let sql = attrs.get("custom_sql").and_then(Value::as_str).map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
            let sql = sql.ok_or_else(|| record_invalid(format!("Custom sql can't be blank ({owner})")))?;
            if !sql.contains("@expression") {
                return Err(record_invalid(format!("Custom sql must include @expression ({owner})")));
            }
            static AGGREGATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(avg|sum|min|max|count)\(").unwrap());
            if AGGREGATE.is_match(&sql) {
                return Err(record_invalid(format!("Custom sql must not include aggregation function ({owner})")));
            }
            attrs.insert("custom_sql".into(), json!(sql));
        }
        DecoratorKind::Contribute => {}
    }
    Ok(Decorator { kind, attrs })
}

// ---- aliases

/// Rails `Projection#alias`: the explicit alias, else the one the highest
/// priority decorator lends, else the field's name.
pub fn derived_alias(p: &Projection, field_name: Option<&str>) -> String {
    if let Some(a) = &p.alias {
        return a.clone();
    }
    let name = field_name.unwrap_or("");
    let mut lent: Vec<(i32, String)> = p.decorators.iter().filter_map(|d| d.alias(name).map(|a| (d.priority(), a))).collect();
    if !lent.is_empty() {
        lent.sort_by_key(|(pr, _)| *pr);
        return lent.pop().unwrap().1;
    }
    name.to_string()
}

/// Rails `String#humanize` for a predicate name: `top_n` reads `Top n`.
fn humanize(s: &str) -> String {
    let mut out = s.replace('_', " ");
    if let Some(first) = out.get(..1) {
        let upper = first.to_uppercase();
        out.replace_range(..1, &upper);
    }
    out
}

/// Each projection's format and display type checked and put in one
/// shape, now that every column the query names is known: a projection's
/// template may read another of them. A projection that says nothing
/// keeps nothing here; the field's are taken where the columns are made.
fn present(cx: &Cx, projections: &mut [Projection]) -> Result<()> {
    use zsql_semantic::presentation::{self, Scope};
    let columns: Vec<String> = projections.iter().map(|p| display_alias(cx, p)).collect();
    for (i, p) in projections.iter_mut().enumerate() {
        let owner = &columns[i];
        let bad = |e: String| record_invalid(format!("Projection {owner}: {e}"));
        // A decorated column is not the field's type (an extracted month
        // is a number), so only a bare one is held to the field's.
        let data_type = match (&p.calculation_data_type, &p.field_uid) {
            (Some(t), _) => Some(t.clone()),
            (None, Some(uid)) if p.decorators.is_empty() => cx
                .semantic
                .field_by_uid(uid, p.field_kind)
                .and_then(|f| serde_json::to_value(f.data_type).ok())
                .and_then(|v| v.as_str().map(str::to_string)),
            _ => None,
        };
        if let Some(f) = p.format.take() {
            p.format = presentation::format(&f, Scope::Query(&columns)).map_err(bad)?;
        }
        if let Some(d) = p.display_type.take() {
            p.display_type = presentation::display(&d, data_type.as_deref(), Scope::Query(&columns)).map_err(bad)?;
        }
    }
    Ok(())
}

fn display_alias(cx: &Cx, p: &Projection) -> String {
    let name = p.field_uid.as_deref().and_then(|u| cx.semantic.field_by_uid(u, p.field_kind)).map(|f| f.name.as_str());
    derived_alias(p, name)
}

fn alias_matches(cx: &Cx, p: &Projection, other: &str) -> bool {
    display_alias(cx, p).trim().to_lowercase() == other.trim().to_lowercase()
}

// ---- filters

/// Lowers and validates projection-scoped filters (`ProjectionSpec.filters`).
fn lower_projection_filters(
    cx: &Cx,
    spec: Option<&Value>,
    override_filters: bool,
    alias: Option<&str>,
    proj_ref: &str,
    field_kind: Option<FieldKind>,
) -> Result<(Vec<Filter>, Option<Tree>)> {
    let (filters, tree) = lower_filters(cx, spec, &format!("{proj_ref}.f"), None)?;
    validate_no_top_n_in_or(&filters, tree.as_ref())?;
    if filters.is_empty() && !override_filters {
        return Ok((vec![], None));
    }
    let Some(alias) = alias else {
        return Err(record_invalid(
            "A projection with `filters` or `override_filters` must declare an explicit `alias` so later `[Field]` references stay unambiguous",
        ));
    };
    if override_filters && filters.is_empty() {
        return Err(record_invalid(format!("override_filters on '{alias}' requires at least one filter")));
    }
    if field_kind == Some(FieldKind::Dimension) {
        return Err(record_invalid(format!(
            "Projection filters on '{alias}' apply only to measures or measure calculations, not dimensions"
        )));
    }
    for f in &filters {
        let is_msr = f.field_kind == Some(FieldKind::Measure)
            || f.value_field.as_ref().map(|o| o.field_kind == FieldKind::Measure).unwrap_or(false)
            || f.value_end_field.as_ref().map(|o| o.field_kind == FieldKind::Measure).unwrap_or(false);
        if is_msr {
            let name = cx
                .semantic
                .field_by_uid(&f.field_uid, f.field_kind)
                .map(|fld| fld.name.as_str())
                .unwrap_or(&f.field_uid);
            return Err(record_invalid(format!(
                "Projection filters on '{alias}' support dimension filters only (got measure '{name}'). Use a segment for entity cohorts or a PostAgg CASE expression for group masking."
            )));
        }
    }
    Ok((filters, tree))
}

/// Lowers `ProjectionSpec.lod` (`"row"`, `{"include": [...]}`, `{"exclude": [...]}`,
/// `{"fixed": [...]}` + optional `query_filters`) and enforces mandatory `alias`.
fn lower_lod(
    cx: &Cx,
    spec: Option<&Value>,
    alias: Option<&str>,
    field_kind: Option<FieldKind>,
) -> Result<Option<crate::Lod>> {
    let Some(val) = spec.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let alias = alias.ok_or_else(|| {
        record_invalid("A projection with `lod` must declare an explicit `alias` so later `[Field]` references stay unambiguous")
    })?;
    if field_kind == Some(FieldKind::Dimension) {
        return Err(record_invalid(format!(
            "lod on '{alias}' cannot be applied to a dimension projection; apply `lod` to a calculation or measure"
        )));
    }
    let lod = match val {
        Value::String(s) if s.trim().eq_ignore_ascii_case("row") => {
            crate::Lod { kind: crate::LodKind::Row, query_filters: crate::LodQueryFilters::Apply }
        }
        Value::String(other) => {
            return Err(invalid(format!(
                "lod on '{alias}': unknown string '{other}'; expected \"row\" or an object with `include`, `exclude`, or `fixed`"
            )));
        }
        Value::Object(map) => {
            let mut mode_keys: Vec<&str> = Vec::new();
            let mut query_filters = crate::LodQueryFilters::Apply;
            for (k, v) in map {
                match k.as_str() {
                    "include" | "exclude" | "fixed" => mode_keys.push(k.as_str()),
                    "query_filters" => {
                        let s = v.as_str().ok_or_else(|| {
                            invalid(format!("lod on '{alias}': `query_filters` must be \"apply\", \"ignore\", or \"ignore_excluded\""))
                        })?;
                        query_filters = match s.trim().to_ascii_lowercase().as_str() {
                            "apply" => crate::LodQueryFilters::Apply,
                            "ignore" => crate::LodQueryFilters::Ignore,
                            "ignore_excluded" => crate::LodQueryFilters::IgnoreExcluded,
                            other => {
                                return Err(invalid(format!(
                                    "lod on '{alias}': unknown `query_filters` '{other}'; expected \"apply\", \"ignore\", or \"ignore_excluded\""
                                )));
                            }
                        };
                    }
                    other => {
                        return Err(invalid(format!(
                            "lod on '{alias}': unknown key '{other}'; expected `include`, `exclude`, `fixed`, and optional `query_filters`"
                        )));
                    }
                }
            }
            if mode_keys.len() != 1 {
                return Err(invalid(format!(
                    "lod on '{alias}': specify exactly one of `include`, `exclude`, or `fixed`"
                )));
            }
            let mode = mode_keys[0];
            let raw_dims = map.get(mode).and_then(Value::as_array).ok_or_else(|| {
                invalid(format!("lod on '{alias}': `{mode}` must be an array of dimension references"))
            })?;
            if matches!(mode, "include" | "exclude") && raw_dims.is_empty() {
                return Err(invalid(format!("lod on '{alias}': `{mode}` requires at least one dimension")));
            }
            let mut dims = Vec::with_capacity(raw_dims.len());
            for entry in raw_dims {
                let ld = lower_lod_dim(cx, entry, alias)?;
                if !dims.contains(&ld) {
                    dims.push(ld);
                }
            }
            if mode == "include" && query_filters == crate::LodQueryFilters::IgnoreExcluded {
                return Err(record_invalid(format!(
                    "lod on '{alias}': `query_filters: \"ignore_excluded\"` is only valid with `exclude` or `fixed`"
                )));
            }
            let kind = match mode {
                "include" => crate::LodKind::Include(dims),
                "exclude" => crate::LodKind::Exclude(dims),
                "fixed" => crate::LodKind::Fixed(dims),
                _ => unreachable!(),
            };
            crate::Lod { kind, query_filters }
        }
        other => {
            return Err(invalid(format!(
                "lod on '{alias}': expected \"row\" or an object with `include`, `exclude`, or `fixed`, not {other}"
            )));
        }
    };
    if field_kind == Some(FieldKind::Measure)
        && matches!(lod.kind, crate::LodKind::Row | crate::LodKind::Include(_))
    {
        return Err(record_invalid(format!(
            "lod on plain measure '{alias}' supports `exclude` or `fixed` only; use an aggregating calculation for `row` or `include`"
        )));
    }
    Ok(Some(lod))
}

fn lower_lod_dim(cx: &Cx, entry: &Value, owner: &str) -> Result<crate::LodDim> {
    match entry {
        Value::String(s) => {
            let f = cx.resolve(s, Some("dimension"))?;
            Ok(crate::LodDim { field_uid: f.uid.clone(), decorators: vec![] })
        }
        Value::Object(map) => {
            let field_val = map.get("field").ok_or_else(|| {
                invalid(format!("lod on '{owner}': dimension object must specify `field`"))
            })?;
            let src = ref_text(field_val)?;
            let f = cx.resolve(&src, Some("dimension"))?;
            let mut decorators = Vec::new();
            if let Some(decs_val) = map.get("decorators") {
                let dec_specs: Vec<DecoratorSpec> = serde_json::from_value(decs_val.clone()).map_err(|e| {
                    invalid(format!("lod on '{owner}': malformed decorators on '{}': {e}", f.name))
                })?;
                for d in &dec_specs {
                    decorators.push(lower_decorator(d, Some(f), &src)?);
                }
            }
            for k in map.keys() {
                if k != "field" && k != "decorators" {
                    return Err(invalid(format!("lod on '{owner}': unknown key '{k}' in dimension object")));
                }
            }
            Ok(crate::LodDim { field_uid: f.uid.clone(), decorators })
        }
        other => Err(invalid(format!(
            "lod on '{owner}': dimension entry must be a dimension name/uid or {{\"field\": ..., \"decorators\": [...]}} object, not {other}"
        ))),
    }
}

/// Validates query-wide LOD constraints once all projections and query filters are lowered.
fn validate_lods(cx: &Cx, projections: &[Projection], filters: &[Filter], filter_tree: Option<&Tree>) -> Result<()> {
    let proj_dim_uids: Vec<String> = projections
        .iter()
        .filter(|p| !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension))
        .filter_map(|p| p.field_uid.clone())
        .collect();
    let dim_name = |uid: &str| -> String {
        cx.semantic
            .field_by_uid(uid, Some(FieldKind::Dimension))
            .map(|f| f.name.clone())
            .unwrap_or_else(|| uid.to_string())
    };
    for p in projections {
        let Some(lod) = &p.lod else { continue };
        let alias = display_alias(cx, p);
        // v1 scope (§7): refuse contribute / temporalize on lod: exclude or lod: fixed measures.
        if p.is_measure_like()
            && matches!(lod.kind, crate::LodKind::Exclude(_) | crate::LodKind::Fixed(_))
            && p.decorators.iter().any(|d| matches!(d.kind, DecoratorKind::Contribute | DecoratorKind::Temporalize))
        {
            return Err(record_invalid(format!(
                "Projection '{alias}': `contribute` and `temporalize` are not supported on `lod: exclude` or `lod: fixed` measures yet"
            )));
        }
        match &lod.kind {
            crate::LodKind::Exclude(dims) => {
                for d in dims {
                    if !proj_dim_uids.contains(&d.field_uid) {
                        return Err(record_invalid(format!(
                            "lod: exclude on '{alias}' names dimension '{}', which is not projected by the query",
                            dim_name(&d.field_uid)
                        )));
                    }
                }
                if lod.query_filters == crate::LodQueryFilters::IgnoreExcluded {
                    if let Some(tree) = filter_tree {
                        for d in dims {
                            if field_in_or_branch(tree, filters, &d.field_uid) {
                                return Err(record_invalid(format!(
                                    "lod: exclude with query_filters: \"ignore_excluded\" on '{alias}' cannot drop '{}' because it appears inside an OR branch of the query's filters",
                                    dim_name(&d.field_uid)
                                )));
                            }
                        }
                    }
                }
            }
            crate::LodKind::Fixed(dims) => {
                if !p.is_calculation() {
                    for d in dims {
                        if !proj_dim_uids.contains(&d.field_uid) {
                            return Err(record_invalid(format!(
                                "lod: fixed on plain measure '{alias}' names dimension '{}', which is not projected by the query; use an aggregating calculation (e.g. avg([{}])) to roll up entity-level totals",
                                dim_name(&d.field_uid),
                                p.field_uid
                                    .as_deref()
                                    .and_then(|u| cx.semantic.field_by_uid(u, Some(FieldKind::Measure)))
                                    .map(|f| f.name.as_str())
                                    .unwrap_or(&alias)
                            )));
                        }
                    }
                }
                if lod.query_filters == crate::LodQueryFilters::IgnoreExcluded {
                    if let Some(tree) = filter_tree {
                        let kept_uids: Vec<&str> = dims.iter().map(|d| d.field_uid.as_str()).collect();
                        for f in filters {
                            let mut dim_uids: Vec<&str> = Vec::new();
                            if f.field_kind == Some(FieldKind::Dimension) {
                                dim_uids.push(&f.field_uid);
                            }
                            if let Some(o) = &f.value_field {
                                if o.field_kind == FieldKind::Dimension {
                                    dim_uids.push(&o.field_uid);
                                }
                            }
                            if let Some(o) = &f.value_end_field {
                                if o.field_kind == FieldKind::Dimension {
                                    dim_uids.push(&o.field_uid);
                                }
                            }
                            for uid in dim_uids {
                                if !kept_uids.contains(&uid) && field_in_or_branch(tree, filters, uid) {
                                    return Err(record_invalid(format!(
                                        "lod: fixed with query_filters: \"ignore_excluded\" on '{alias}' cannot drop '{}' because it appears inside an OR branch of the query's filters",
                                        dim_name(uid)
                                    )));
                                }
                            }
                        }
                    }
                }
            }
            crate::LodKind::Row | crate::LodKind::Include(_) => {}
        }
    }
    Ok(())
}

fn lod_spec(lod: &crate::Lod) -> Value {
    let dim_val = |d: &crate::LodDim| -> Value {
        if d.decorators.is_empty() {
            Value::String(d.field_uid.clone())
        } else {
            json!({
                "field": d.field_uid,
                "decorators": d.decorators.iter().map(decorator_spec).collect::<Vec<_>>()
            })
        }
    };
    match &lod.kind {
        crate::LodKind::Row => Value::String("row".into()),
        crate::LodKind::Include(dims) => {
            let mut m = serde_json::Map::new();
            m.insert("include".into(), Value::Array(dims.iter().map(dim_val).collect()));
            if lod.query_filters != crate::LodQueryFilters::Apply {
                m.insert("query_filters".into(), json!(lod.query_filters));
            }
            Value::Object(m)
        }
        crate::LodKind::Exclude(dims) => {
            let mut m = serde_json::Map::new();
            m.insert("exclude".into(), Value::Array(dims.iter().map(dim_val).collect()));
            if lod.query_filters != crate::LodQueryFilters::Apply {
                m.insert("query_filters".into(), json!(lod.query_filters));
            }
            Value::Object(m)
        }
        crate::LodKind::Fixed(dims) => {
            let mut m = serde_json::Map::new();
            m.insert("fixed".into(), Value::Array(dims.iter().map(dim_val).collect()));
            if lod.query_filters != crate::LodQueryFilters::Apply {
                m.insert("query_filters".into(), json!(lod.query_filters));
            }
            Value::Object(m)
        }
    }
}

/// True when any filter leaf referencing `field_uid` sits inside an `or` group
/// of `tree`.
fn field_in_or_branch(tree: &Tree, filters: &[Filter], field_uid: &str) -> bool {
    fn walk(node: &Tree, filters: &[Filter], field_uid: &str, under_or: bool) -> bool {
        match node {
            Tree::Leaf(r) => {
                if !under_or {
                    return false;
                }
                filters.iter().find(|f| f.reference == *r).is_some_and(|f| {
                    f.field_uid == field_uid
                        || f.value_field.as_ref().is_some_and(|o| o.field_uid == field_uid)
                        || f.value_end_field.as_ref().is_some_and(|o| o.field_uid == field_uid)
                })
            }
            Tree::Group(op, kids) => {
                let is_or = under_or || op.eq_ignore_ascii_case("or");
                kids.iter().any(|k| walk(k, filters, field_uid, is_or))
            }
        }
    }
    walk(tree, filters, field_uid, false)
}

fn lower_filters(
    cx: &Cx,
    spec: Option<&Value>,
    prefix: &str,
    projections: Option<&[Projection]>,
) -> Result<(Vec<Filter>, Option<Tree>)> {
    let Some(node) = spec.map(parse_filters).transpose()?.flatten() else { return Ok((vec![], None)) };
    let flat = matches!(&node, FilterNodeSpec::Group(op, kids) if op == "and" && kids.iter().all(|k| matches!(k, FilterNodeSpec::Leaf(_))));
    let mut filters = Vec::new();
    let tree = lower_filter_node(cx, &node, prefix, projections, &mut filters)?;
    Ok((filters, if flat { None } else { Some(tree) }))
}

fn lower_filter_node(
    cx: &Cx,
    node: &FilterNodeSpec,
    prefix: &str,
    projections: Option<&[Projection]>,
    out: &mut Vec<Filter>,
) -> Result<Tree> {
    match node {
        FilterNodeSpec::Leaf(leaf) => {
            let f = lower_filter(cx, leaf, format!("{prefix}f{}", out.len()), out.len() as i64, projections)?;
            let r = f.reference.clone();
            out.push(f);
            Ok(Tree::Leaf(r))
        }
        FilterNodeSpec::Group(op, kids) => {
            let kids = kids.iter().map(|k| lower_filter_node(cx, k, prefix, projections, out)).collect::<Result<Vec<_>>>()?;
            Ok(Tree::Group(op.clone(), kids))
        }
    }
}

/// Exact-match semantic lookup (uid, exact name, or exact synonym — NEVER fuzzy).
fn exact_semantic_fields<'a>(semantic: &'a SemanticModel, raw: &str, kind_hint: Option<FieldKind>) -> Vec<&'a Field> {
    let (base, suf) = match raw.trim().rsplit_once('@') {
        Some((l, r)) if r.eq_ignore_ascii_case("d") => (l.trim(), Some(FieldKind::Dimension)),
        Some((l, r)) if r.eq_ignore_ascii_case("m") => (l.trim(), Some(FieldKind::Measure)),
        _ => (raw.trim(), None),
    };
    let want_kind = kind_hint.or(suf);
    let want = base.to_lowercase();
    semantic
        .fields()
        .iter()
        .filter(|f| want_kind.is_none_or(|k| f.kind == k))
        .filter(|f| {
            f.uid.eq_ignore_ascii_case(&want)
                || f.name.trim().eq_ignore_ascii_case(&want)
                || f.synonyms.iter().any(|s| s.trim().eq_ignore_ascii_case(&want))
        })
        .collect()
}

enum FilterTarget<'a, 'p> {
    Field(&'a Field),
    Alias(&'p Projection),
}

fn resolve_filter_target<'a, 'p>(
    cx: &'a Cx<'a>,
    source: &str,
    field_type: Option<&str>,
    projections: Option<&'p [Projection]>,
) -> Result<FilterTarget<'a, 'p>> {
    let ft_norm = field_type.map(|s| s.trim().to_ascii_lowercase());
    let is_plain_field_proj = |p: &Projection, f: &Field| -> bool {
        !p.is_calculation()
            && p.field_uid.as_deref() == Some(f.uid.as_str())
            && p.field_kind == Some(f.kind)
            && p.decorators.is_empty()
            && !p.is_filtered()
            && !p.has_lod()
    };
    let find_aliases = |projs: &'p [Projection]| -> Vec<&'p Projection> {
        let want = source.trim().to_lowercase();
        projs.iter().filter(|p| display_alias(cx, p).trim().to_lowercase() == want).collect()
    };

    if ft_norm.as_deref() == Some("alias") {
        let projs = projections.ok_or_else(|| {
            record_invalid(format!("field_type: \"alias\" on '{source}' is only supported in top-level query filters"))
        })?;
        let hits = find_aliases(projs);
        // Prefer a non-plain (calc/decorated/filtered/LOD) projection when both a plain field and a derived alias share the name.
        let picked = hits
            .iter()
            .copied()
            .find(|p| p.is_calculation() || !p.decorators.is_empty() || p.is_filtered() || p.has_lod())
            .or_else(|| hits.first().copied());
        return picked
            .map(FilterTarget::Alias)
            .ok_or_else(|| Error::NotFound(format!("No projection with alias '{source}' found in query")));
    }

    if ft_norm.is_some() || projections.is_none() {
        return Ok(FilterTarget::Field(cx.resolve(source, field_type)?));
    }

    let projs = projections.unwrap();
    let sem_matches = exact_semantic_fields(cx.semantic, source, None);
    let alias_hits = find_aliases(projs);

    match (sem_matches.len(), alias_hits.first().copied()) {
        (0, Some(p)) => Ok(FilterTarget::Alias(p)),
        (1, Some(_)) => {
            let f = sem_matches[0];
            // Unambiguous ONLY if every matching projection is an undecorated, unfiltered, non-LOD plain projection of that exact same field.
            let non_plain = alias_hits.iter().copied().find(|p| !is_plain_field_proj(p, f));
            if let Some(p) = non_plain {
                let kind_word = match f.kind {
                    FieldKind::Dimension => "dimension",
                    FieldKind::Measure => "measure",
                };
                Err(Error::Ambiguous(format!(
                    "Filter field '{source}' matches both semantic {kind_word} '{}' and projection alias '{}'. Set `field_type: \"alias\"` or `field_type: \"{kind_word}\"` to disambiguate.",
                    f.name,
                    display_alias(cx, p)
                )))
            } else {
                Ok(FilterTarget::Field(f))
            }
        }
        (n, Some(p)) if n > 1 => Err(Error::Ambiguous(format!(
            "Filter field '{source}' matches multiple semantic fields and projection alias '{}'. Set `field_type: \"alias\"`, `\"dimension\"`, or `\"measure\"` to disambiguate.",
            display_alias(cx, p)
        ))),
        _ => Ok(FilterTarget::Field(cx.resolve(source, field_type)?)),
    }
}

fn projection_data_type(cx: &Cx, p: &Projection) -> Option<DataType> {
    if p.is_calculation() {
        p.calculation_data_type.as_deref().and_then(DataType::from_name).or(Some(DataType::Decimal))
    } else if let Some(d) = p.decorators.iter().find(|d| d.kind == DecoratorKind::Window) {
        match d.str("function").unwrap_or("") {
            "row_number" | "rank" | "dense_rank" | "ntile" | "count" => Some(DataType::Bigint),
            _ => Some(DataType::Decimal),
        }
    } else if p.decorators.iter().any(|d| matches!(d.kind, DecoratorKind::Contribute | DecoratorKind::Temporalize)) {
        Some(DataType::Decimal)
    } else if let Some(ex) = p.decorators.iter().find(|d| d.kind == DecoratorKind::Extract) {
        match ex.str("extract").unwrap_or("") {
            "day_name" | "month_name" => Some(DataType::String),
            _ => Some(DataType::Integer),
        }
    } else {
        p.field_uid
            .as_deref()
            .and_then(|u| cx.semantic.field_by_uid(u, p.field_kind))
            .and_then(|f| f.data_type)
    }
}

fn predicate_allowed_for_type(dt: Option<DataType>, is_dim: bool, p: Predicate) -> bool {
    use Predicate::*;
    let equality_or_null = matches!(p, Equals | DoesNotEqual | IsNull | IsNotNull);
    let list = matches!(p, InList | ExcludeList);
    let like = matches!(p, StartsWith | Contains | EndsWith | DoesNotContain | DoesNotStartWith | DoesNotEndWith);
    let range = matches!(p, Between | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo);
    let number = matches!(dt, Some(DataType::Integer | DataType::Decimal | DataType::Bigint) | None);
    let date = matches!(dt, Some(DataType::Date | DataType::DateTime));
    if p == Custom || equality_or_null {
        return true;
    }
    match dt {
        Some(DataType::String) => list || like || p == Keyword,
        _ if number && is_dim => list || range,
        _ if number => range,
        _ if date => range,
        _ => false,
    }
}

/// A filter value as text; Rails strips it.
fn scalar_text(v: Option<&Value>) -> Result<Option<String>> {
    Ok(match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        Some(other) => return Err(invalid(format!("a filter value must be a scalar, got {other}"))),
    })
}

fn lower_filter(
    cx: &Cx,
    leaf: &FilterLeafSpec,
    reference: String,
    ordinal: i64,
    projections: Option<&[Projection]>,
) -> Result<Filter> {
    let source = ref_text(&leaf.field)?;
    let target = resolve_filter_target(cx, &source, leaf.field_type.as_deref(), projections)?;
    let predicate: Predicate = serde_json::from_value(Value::String(leaf.predicate.trim().to_lowercase()))
        .map_err(|_| invalid(format!("'{}' is not a predicate (filter on {source})", leaf.predicate)))?;
    let present = |v: &Option<Value>| v.as_ref().is_some_and(|v| !v.is_null());

    // Handle alias-targeted filters (§8.1).
    if let FilterTarget::Alias(proj) = target {
        if predicate == Predicate::TopN {
            return Err(record_invalid(format!(
                "Predicate top_n cannot target projection alias '{}'; apply top_n to a semantic dimension instead",
                display_alias(cx, proj)
            )));
        }
        if !leaf.partition_by.is_empty() || leaf.direction.is_some() || leaf.with_ties {
            return Err(record_invalid("partition_by, direction, and with_ties are only valid with predicate `top_n`"));
        }
        if present(&leaf.value_field) || present(&leaf.value_end_field) {
            return lower_alias_comparison(cx, leaf, proj, predicate, source, reference, ordinal, projections);
        }
        let dt = projection_data_type(cx, proj);
        let is_dim = !proj.is_measure_like();
        if !predicate_allowed_for_type(dt, is_dim, predicate) {
            return Err(record_invalid(format!(
                "Predicate {} is not supported for alias '{}'.",
                humanize(predicate.name()),
                display_alias(cx, proj)
            )));
        }
        let value = scalar_text(leaf.value.as_ref())?;
        let value_end = scalar_text(leaf.value_end.as_ref())?;
        let value_required = !matches!(predicate, Predicate::IsNull | Predicate::IsNotNull);
        if value_required && value.is_none() {
            return Err(record_invalid(format!("Filter value can't be blank ({} on {source})", predicate.name())));
        }
        if predicate == Predicate::Between && value_end.is_none() {
            return Err(record_invalid(format!("Filter value end can't be blank (between on {source})")));
        }
        let numeric = |s: &str| s.trim().parse::<f64>().is_ok_and(f64::is_finite);
        let number_field = matches!(dt, Some(DataType::Integer | DataType::Decimal | DataType::Bigint));
        if value_required {
            if let Some(v) = &value {
                if number_field && matches!(predicate, Predicate::InList | Predicate::ExcludeList) && v.split(',').any(|x| !numeric(x)) {
                    return Err(record_invalid(format!("Filter value values must be numeric ({source})")));
                }
                if number_field
                    && !matches!(
                        predicate,
                        Predicate::InList | Predicate::ExcludeList | Predicate::TopN | Predicate::Custom | Predicate::Keyword
                    )
                    && !numeric(v)
                {
                    return Err(record_invalid(format!("Filter value is not a number ({source})")));
                }
            }
            if number_field && predicate == Predicate::Between {
                if let Some(ve) = &value_end {
                    if !numeric(ve) {
                        return Err(record_invalid(format!("Filter value end is not a number ({source})")));
                    }
                }
            }
        }
        return Ok(Filter {
            reference,
            field_uid: proj.field_uid.clone().unwrap_or_else(|| display_alias(cx, proj)),
            field_kind: Some(if is_dim { FieldKind::Dimension } else { FieldKind::Measure }),
            predicate,
            filter_value: value,
            filter_value_end: value_end,
            top_n_measure: None,
            value_field: None,
            value_end_field: None,
            target_projection: Some(proj.reference.clone()),
            partition_by: vec![],
            top_n_direction: None,
            top_n_with_ties: false,
            top_n_measure_proj: None,
            ordinal,
            source_ref: Some(source),
        });
    }

    let FilterTarget::Field(field) = target else { unreachable!() };
    if predicate != Predicate::TopN && (!leaf.partition_by.is_empty() || leaf.direction.is_some() || leaf.with_ties) {
        return Err(record_invalid("partition_by, direction, and with_ties are only valid with predicate `top_n`"));
    }
    if present(&leaf.value_field) || present(&leaf.value_end_field) {
        return lower_comparison(cx, leaf, field, predicate, source, reference, ordinal, projections);
    }
    if !predicate_allowed(field, predicate) {
        return Err(record_invalid(format!("Predicate {} predicate is not supported for {}.", humanize(predicate.name()), field.name)));
    }
    if predicate == Predicate::TopN && field.kind != FieldKind::Dimension {
        return Err(record_invalid(format!("Predicate top n can only be applied to a dimension field ({source})")));
    }

    let mut value = scalar_text(leaf.value.as_ref())?;
    let value_end = scalar_text(leaf.value_end.as_ref())?;
    // top_n's shorthand: "N:measure".
    let mut top_n_measure_raw = match &leaf.top_n_measure {
        None | Some(Value::Null) => None,
        Some(v) => Some(ref_text(v)?),
    };
    if predicate == Predicate::TopN {
        if let Some((count, measure)) = value.as_deref().and_then(|v| v.split_once(':')) {
            let (count, measure) = (count.to_string(), measure.to_string());
            value = Some(count);
            if top_n_measure_raw.is_none() {
                top_n_measure_raw = Some(measure);
            }
        }
    }

    // Resolve `top_n_measure`: accepts semantic measures OR Aggregate/plain PostAgg calc aliases (§8.2).
    let mut top_n_measure: Option<String> = None;
    let mut top_n_measure_proj: Option<String> = None;
    if let Some(m_raw) = top_n_measure_raw {
        let alias_hit = projections.and_then(|ps| {
            let want = m_raw.trim().to_lowercase();
            ps.iter().find(|p| display_alias(cx, p).trim().to_lowercase() == want)
        });
        let sem_hit = exact_semantic_fields(cx.semantic, &m_raw, Some(FieldKind::Measure));
        if let Some(p) = alias_hit {
            let plain_same = !p.is_calculation()
                && p.decorators.is_empty()
                && !p.is_filtered()
                && !p.has_lod()
                && sem_hit.first().is_some_and(|f| p.field_uid.as_deref() == Some(f.uid.as_str()));
            if plain_same {
                top_n_measure = p.field_uid.clone();
            } else {
                let has_forbidden_dep = |root: &Projection, all: &[Projection]| -> bool {
                    fn check(p: &Projection, all: &[Projection], aggs: &[&str], visited: &mut Vec<String>) -> bool {
                        if visited.contains(&p.reference) {
                            return false;
                        }
                        visited.push(p.reference.clone());
                        if p.is_filtered()
                            || p.has_lod()
                            || p.decorators.iter().any(|d| {
                                matches!(d.kind, DecoratorKind::Window | DecoratorKind::Contribute | DecoratorKind::Temporalize)
                            })
                            || (p.is_calculation()
                                && p.sql.as_deref().is_some_and(|s| crate::expr::analyze_aggregates(s, aggs, "\"@exp\"").1))
                        {
                            return true;
                        }
                        for pref in &p.projection_refs {
                            if let Some(peer) = all.iter().find(|x| {
                                x.reference == *pref
                                    || x.alias.as_deref().is_some_and(|a| a.trim().eq_ignore_ascii_case(pref))
                            }) {
                                if check(peer, all, aggs, visited) {
                                    return true;
                                }
                            }
                        }
                        false
                    }
                    let aggs: Vec<&str> = cx.aggregates.iter().map(String::as_str).collect();
                    check(root, all, &aggs, &mut Vec::new())
                };
                if has_forbidden_dep(p, projections.unwrap_or(&[])) {
                    return Err(record_invalid(format!(
                        "top_n_measure '{}' cannot use a filtered, window, temporalize, contribute, or LOD projection in v1",
                        display_alias(cx, p)
                    )));
                }
                if !p.is_measure_like() {
                    return Err(record_invalid(format!(
                        "top_n_measure '{}' must be a measure or measure calculation",
                        display_alias(cx, p)
                    )));
                }
                top_n_measure_proj = Some(p.reference.clone());
            }
        } else {
            top_n_measure = Some(cx.resolve(&m_raw, Some("measure"))?.uid.clone());
        }
    }

    // Resolve `partition_by` dimensions and `direction` for `top_n`.
    let mut partition_by: Vec<String> = Vec::with_capacity(leaf.partition_by.len());
    for pv in &leaf.partition_by {
        let pt = ref_text(pv)?;
        let df = cx.resolve(&pt, Some("dimension"))?;
        if df.id == field.id {
            return Err(record_invalid(format!(
                "top_n partition_by cannot include the ranked dimension '{}' itself",
                field.name
            )));
        }
        if !partition_by.contains(&df.uid) {
            partition_by.push(df.uid.clone());
        }
    }
    let top_n_direction = match leaf.direction.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("desc") => None,
        Some("asc") => Some(OrderBy::Asc),
        Some(other) => return Err(invalid(format!("top_n direction '{other}' is not valid (use desc or asc)"))),
    };

    let value_required = !matches!(predicate, Predicate::IsNull | Predicate::IsNotNull);
    if value_required && value.is_none() {
        return Err(record_invalid(format!("Filter value can't be blank ({} on {source})", predicate.name())));
    }
    if predicate == Predicate::Between && value_end.is_none() {
        return Err(record_invalid(format!("Filter value end can't be blank (between on {source})")));
    }
    // Rails `numericality_of_filter_values`.
    let numeric = |s: &str| s.trim().parse::<f64>().is_ok_and(f64::is_finite);
    let number_field = matches!(field.data_type, Some(DataType::Integer | DataType::Decimal | DataType::Bigint));
    if value_required {
        if let Some(v) = &value {
            if number_field && matches!(predicate, Predicate::InList | Predicate::ExcludeList) && v.split(',').any(|x| !numeric(x)) {
                return Err(record_invalid(format!("Filter value values must be numeric ({source})")));
            }
            if predicate == Predicate::TopN && !v.trim().parse::<u64>().is_ok_and(|n| n >= 1) {
                return Err(record_invalid(format!("Filter value value must be a positive integer ({source})")));
            }
            if number_field
                && !matches!(
                    predicate,
                    Predicate::InList | Predicate::ExcludeList | Predicate::TopN | Predicate::Custom | Predicate::Keyword
                )
                && !numeric(v)
            {
                return Err(record_invalid(format!("Filter value is not a number ({source})")));
            }
        }
        if number_field && predicate == Predicate::Between {
            if let Some(ve) = &value_end {
                if !numeric(ve) {
                    return Err(record_invalid(format!("Filter value end is not a number ({source})")));
                }
            }
        }
    }

    Ok(Filter {
        reference,
        field_uid: field.uid.clone(),
        field_kind: Some(field.kind),
        predicate,
        filter_value: value,
        filter_value_end: value_end,
        top_n_measure,
        value_field: None,
        value_end_field: None,
        target_projection: None,
        partition_by,
        top_n_direction,
        top_n_with_ties: leaf.with_ties,
        top_n_measure_proj,
        ordinal,
        source_ref: Some(source),
    })
}

/// What a field is compared as: two fields compare when they share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Number,
    Date,
    String,
    Boolean,
}

impl Family {
    /// A measure without a type is a number, as a calculation is.
    fn of(field: &Field) -> Option<Family> {
        match field.data_type {
            Some(DataType::Integer | DataType::Decimal | DataType::Bigint) => Some(Family::Number),
            Some(DataType::Date | DataType::DateTime) => Some(Family::Date),
            Some(DataType::String) => Some(Family::String),
            Some(DataType::Boolean) => Some(Family::Boolean),
            Some(DataType::Binary) => None,
            None if field.kind == FieldKind::Measure => Some(Family::Number),
            None => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Family::Number => "number",
            Family::Date => "date",
            Family::String => "string",
            Family::Boolean => "boolean",
        }
    }

    fn allows(self, p: Predicate) -> bool {
        use Predicate::*;
        let equality = matches!(p, Equals | DoesNotEqual);
        match self {
            Family::Number | Family::Date => {
                equality || matches!(p, GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo | Between)
            }
            Family::String => {
                equality || matches!(p, Contains | StartsWith | EndsWith | DoesNotContain | DoesNotStartWith | DoesNotEndWith)
            }
            Family::Boolean => equality,
        }
    }
}

/// The predicate read from the other side: `a > b` is `b < a`.
fn flipped(p: Predicate) -> Predicate {
    use Predicate::*;
    match p {
        GreaterThan => LessThan,
        GreaterThanOrEqualTo => LessThanOrEqualTo,
        LessThan => GreaterThan,
        LessThanOrEqualTo => GreaterThanOrEqualTo,
        other => other,
    }
}

fn operand(field: &Field) -> crate::query::Operand {
    crate::query::Operand { field_uid: field.uid.clone(), field_kind: field.kind, target_projection: None }
}

fn alias_operand(cx: &Cx, p: &Projection) -> crate::query::Operand {
    crate::query::Operand {
        field_uid: p.field_uid.clone().unwrap_or_else(|| display_alias(cx, p)),
        field_kind: if p.is_measure_like() { FieldKind::Measure } else { FieldKind::Dimension },
        target_projection: Some(p.reference.clone()),
    }
}

fn family_of_type(dt: Option<DataType>) -> Option<Family> {
    match dt {
        Some(DataType::Integer | DataType::Decimal | DataType::Bigint) | None => Some(Family::Number),
        Some(DataType::Date | DataType::DateTime) => Some(Family::Date),
        Some(DataType::String) => Some(Family::String),
        Some(DataType::Boolean) => Some(Family::Boolean),
        Some(DataType::Binary) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn lower_alias_comparison(
    cx: &Cx,
    leaf: &FilterLeafSpec,
    lhs: &Projection,
    predicate: Predicate,
    source: String,
    reference: String,
    ordinal: i64,
    projections: Option<&[Projection]>,
) -> Result<Filter> {
    let present = |v: &Option<Value>| v.as_ref().is_some_and(|v| !v.is_null());
    if present(&leaf.value) || present(&leaf.value_end) {
        return Err(record_invalid(format!(
            "A filter compares {source} with a value or with a field, not both: give value or value_field"
        )));
    }
    let resolve_op = |v: &Option<Value>| -> Result<Option<(crate::query::Operand, Option<Family>)>> {
        let Some(v) = v.as_ref().filter(|v| !v.is_null()) else { return Ok(None) };
        let t = ref_text(v)?;
        match resolve_filter_target(cx, &t, None, projections)? {
            FilterTarget::Field(f) => Ok(Some((operand(f), Family::of(f)))),
            FilterTarget::Alias(p) => Ok(Some((alias_operand(cx, p), family_of_type(projection_data_type(cx, p))))),
        }
    };
    let (other, end) = (resolve_op(&leaf.value_field)?, resolve_op(&leaf.value_end_field)?);
    let (other_op, other_fam) = other.ok_or_else(|| record_invalid(format!("value_end_field needs a value_field beside it ({source})")))?;
    if predicate == Predicate::Between && end.is_none() {
        return Err(record_invalid(format!("Between two fields needs value_end_field as well as value_field ({source})")));
    }
    if predicate != Predicate::Between && end.is_some() {
        return Err(record_invalid(format!("value_end_field is only for between ({source})")));
    }
    let lhs_fam = family_of_type(projection_data_type(cx, lhs)).ok_or_else(|| {
        record_invalid(format!("{} cannot be compared with another field", display_alias(cx, lhs)))
    })?;
    if other_fam != Some(lhs_fam) || end.as_ref().is_some_and(|(_, f)| *f != Some(lhs_fam)) {
        return Err(record_invalid(format!(
            "Comparison filter on {} compares incompatible types",
            display_alias(cx, lhs)
        )));
    }
    if !lhs_fam.allows(predicate) {
        return Err(record_invalid(format!(
            "Predicate {} does not compare {} values ({})",
            humanize(predicate.name()),
            lhs_fam.name(),
            display_alias(cx, lhs)
        )));
    }
    Ok(Filter {
        reference,
        field_uid: lhs.field_uid.clone().unwrap_or_else(|| display_alias(cx, lhs)),
        field_kind: Some(if lhs.is_measure_like() { FieldKind::Measure } else { FieldKind::Dimension }),
        predicate,
        filter_value: None,
        filter_value_end: None,
        top_n_measure: None,
        value_field: Some(other_op),
        value_end_field: end.map(|(o, _)| o),
        target_projection: Some(lhs.reference.clone()),
        partition_by: vec![],
        top_n_direction: None,
        top_n_with_ties: false,
        top_n_measure_proj: None,
        ordinal,
        source_ref: Some(source),
    })
}

fn measure_bound(name: &str) -> Error {
    record_invalid(format!(
        "Between with a measure for a bound filters a measure: put {name} in field and the bounds in value_field and value_end_field"
    ))
}

/// A filter comparing its field with another field rather than a value.
/// Both sides share a family, the predicate is one that family compares
/// with, and a measure on either side ends up as the filter's own field.
#[allow(clippy::too_many_arguments)]
fn lower_comparison(
    cx: &Cx,
    leaf: &FilterLeafSpec,
    field: &Field,
    predicate: Predicate,
    source: String,
    reference: String,
    ordinal: i64,
    projections: Option<&[Projection]>,
) -> Result<Filter> {
    let present = |v: &Option<Value>| v.as_ref().is_some_and(|v| !v.is_null());
    if present(&leaf.value) || present(&leaf.value_end) {
        return Err(record_invalid(format!(
            "A filter compares {source} with a value or with a field, not both: give value or value_field"
        )));
    }
    if present(&leaf.top_n_measure) {
        return Err(record_invalid(format!("top_n_measure has no meaning on a filter comparing two fields ({source})")));
    }
    // Check if value_field or value_end_field targets a projection alias; if so, handle as alias-aware comparison.
    let rhs_is_alias = [&leaf.value_field, &leaf.value_end_field].iter().any(|v| {
        v.as_ref()
            .filter(|v| !v.is_null())
            .and_then(|v| ref_text(v).ok())
            .is_some_and(|t| matches!(resolve_filter_target(cx, &t, None, projections), Ok(FilterTarget::Alias(_))))
    });
    if rhs_is_alias {
        let resolve_op = |v: &Option<Value>| -> Result<Option<(crate::query::Operand, Option<Family>)>> {
            let Some(v) = v.as_ref().filter(|v| !v.is_null()) else { return Ok(None) };
            let t = ref_text(v)?;
            match resolve_filter_target(cx, &t, None, projections)? {
                FilterTarget::Field(f) => Ok(Some((operand(f), Family::of(f)))),
                FilterTarget::Alias(p) => Ok(Some((alias_operand(cx, p), family_of_type(projection_data_type(cx, p))))),
            }
        };
        let (other, end) = (resolve_op(&leaf.value_field)?, resolve_op(&leaf.value_end_field)?);
        let (other_op, other_fam) = other.ok_or_else(|| record_invalid(format!("value_end_field needs a value_field beside it ({source})")))?;
        if predicate == Predicate::Between && end.is_none() {
            return Err(record_invalid(format!("Between two fields needs value_end_field as well as value_field ({source})")));
        }
        if predicate != Predicate::Between && end.is_some() {
            return Err(record_invalid(format!("value_end_field is only for between ({source})")));
        }
        let lhs_fam = Family::of(field).ok_or_else(|| record_invalid(format!("{} cannot be compared with another field", field.name)))?;
        if other_fam != Some(lhs_fam) || end.as_ref().is_some_and(|(_, f)| *f != Some(lhs_fam)) {
            return Err(record_invalid(format!("Comparison filter on {} compares incompatible types", field.name)));
        }
        if !lhs_fam.allows(predicate) {
            return Err(record_invalid(format!(
                "Predicate {} does not compare {} values ({})",
                humanize(predicate.name()),
                lhs_fam.name(),
                field.name
            )));
        }
        return Ok(Filter {
            reference,
            field_uid: field.uid.clone(),
            field_kind: Some(field.kind),
            predicate,
            filter_value: None,
            filter_value_end: None,
            top_n_measure: None,
            value_field: Some(other_op),
            value_end_field: end.map(|(o, _)| o),
            target_projection: None,
            partition_by: vec![],
            top_n_direction: None,
            top_n_with_ties: false,
            top_n_measure_proj: None,
            ordinal,
            source_ref: Some(source),
        });
    }
    let resolve = |v: &Option<Value>| -> Result<Option<&Field>> {
        match v.as_ref().filter(|v| !v.is_null()) {
            Some(v) => Ok(Some(cx.resolve(&ref_text(v)?, None)?)),
            None => Ok(None),
        }
    };
    let (other, end) = (resolve(&leaf.value_field)?, resolve(&leaf.value_end_field)?);
    let other = other.ok_or_else(|| record_invalid(format!("value_end_field needs a value_field beside it ({source})")))?;
    if predicate == Predicate::Between && end.is_none() {
        return Err(record_invalid(format!("Between two fields needs value_end_field as well as value_field ({source})")));
    }
    if predicate != Predicate::Between && end.is_some() {
        return Err(record_invalid(format!("value_end_field is only for between ({source})")));
    }

    let family = Family::of(field).ok_or_else(|| {
        record_invalid(format!("{} cannot be compared with another field: it is not a number, a date, a string or a boolean", field.name))
    })?;
    for o in std::iter::once(other).chain(end) {
        if o.id == field.id && o.kind == field.kind {
            return Err(record_invalid(format!("A filter compares {} with itself", field.name)));
        }
        if Family::of(o) != Some(family) {
            let theirs = Family::of(o).map(|f| format!("a {}", f.name())).unwrap_or_else(|| "of no comparable type".into());
            return Err(record_invalid(format!(
                "{} is a {} and {} is {theirs}; a filter compares two numbers, two dates, two strings or two booleans",
                field.name,
                family.name(),
                o.name
            )));
        }
    }
    if !family.allows(predicate) {
        return Err(record_invalid(format!(
            "Predicate {} does not compare two {} fields ({} and {})",
            humanize(predicate.name()),
            family.name(),
            field.name,
            other.name
        )));
    }

    // A measure on the value side changes places, so the filter's own
    // field is the measure and the filter is a HAVING wherever it goes.
    let swap = field.kind == FieldKind::Dimension && other.kind == FieldKind::Measure;
    if field.kind == FieldKind::Dimension && predicate == Predicate::Between {
        if let Some(m) = std::iter::once(other).chain(end).find(|o| o.kind == FieldKind::Measure) {
            return Err(measure_bound(&m.name));
        }
    }
    let (field, other, predicate, source) = if swap {
        (other, field, flipped(predicate), ref_text(leaf.value_field.as_ref().expect("value_field"))?)
    } else {
        (field, other, predicate, source)
    };

    Ok(Filter {
        reference,
        field_uid: field.uid.clone(),
        field_kind: Some(field.kind),
        predicate,
        filter_value: None,
        filter_value_end: None,
        top_n_measure: None,
        value_field: Some(operand(other)),
        value_end_field: end.map(operand),
        target_projection: None,
        partition_by: vec![],
        top_n_direction: None,
        top_n_with_ties: false,
        top_n_measure_proj: None,
        ordinal,
        source_ref: Some(source),
    })
}

/// Validates window `frame` spec: `{"unit": "rows"|"range", "start": ..., "end": ...}`.
fn validate_window_frame(frame: &Value, func: &str, owner: &str) -> Result<()> {
    const NO_FRAME: [&str; 8] = ["rank", "dense_rank", "row_number", "percent_rank", "cume_dist", "ntile", "lag", "lead"];
    if NO_FRAME.contains(&func) {
        return Err(record_invalid(format!(
            "window frame on {owner}: `{func}` does not accept a window frame clause"
        )));
    }
    let obj = frame.as_object().ok_or_else(|| {
        invalid(format!("window frame on {owner}: expected an object with `unit`, `start`, and `end`"))
    })?;
    for k in obj.keys() {
        if !matches!(k.as_str(), "unit" | "start" | "end") {
            return Err(invalid(format!("window frame on {owner}: unknown key '{k}' (expected unit, start, end)")));
        }
    }
    let unit = obj
        .get("unit")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if unit != "rows" && unit != "range" {
        return Err(invalid(format!("window frame on {owner}: `unit` must be \"rows\" or \"range\"")));
    }
    #[derive(Clone, Copy)]
    enum Bound {
        UnboundedPreceding,
        Offset(i64),
        UnboundedFollowing,
    }
    let parse_bound = |key: &str| -> Result<Bound> {
        let Some(v) = obj.get(key) else {
            return Err(invalid(format!("window frame on {owner}: missing `{key}`")));
        };
        if let Some(n) = v.as_i64() {
            if n == i64::MIN {
                return Err(invalid(format!("window frame on {owner}: `{key}` offset out of range")));
            }
            return Ok(Bound::Offset(n));
        }
        let s = v.as_str().map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
        match s.as_str() {
            "unbounded_preceding" | "unbounded preceding" => Ok(Bound::UnboundedPreceding),
            "current_row" | "current row" => Ok(Bound::Offset(0)),
            "unbounded_following" | "unbounded following" => Ok(Bound::UnboundedFollowing),
            _ => {
                if let Ok(n) = s.parse::<i64>() {
                    if n == i64::MIN {
                        return Err(invalid(format!("window frame on {owner}: `{key}` offset out of range")));
                    }
                    return Ok(Bound::Offset(n));
                }
                if let Some(rest) = s.strip_suffix(" preceding") {
                    let t = rest.trim();
                    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(n) = t.parse::<i64>() {
                            return Ok(Bound::Offset(-n));
                        }
                    }
                }
                if let Some(rest) = s.strip_suffix(" following") {
                    let t = rest.trim();
                    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(n) = t.parse::<i64>() {
                            return Ok(Bound::Offset(n));
                        }
                    }
                }
                Err(invalid(format!(
                    "window frame on {owner}: invalid `{key}` value '{s}' (use unbounded_preceding, current_row, unbounded_following, or an integer offset)"
                )))
            }
        }
    };
    let start = parse_bound("start")?;
    let end = parse_bound("end")?;
    if matches!(start, Bound::UnboundedFollowing) {
        return Err(invalid(format!("window frame on {owner}: `start` cannot be unbounded_following")));
    }
    if matches!(end, Bound::UnboundedPreceding) {
        return Err(invalid(format!("window frame on {owner}: `end` cannot be unbounded_preceding")));
    }
    if let (Bound::Offset(s), Bound::Offset(e)) = (start, end) {
        if s > e {
            return Err(invalid(format!("window frame on {owner}: `start` ({s}) cannot be after `end` ({e})")));
        }
    }
    Ok(())
}

/// Refuses `top_n` inside any `OR` branch (used for projection-level & segment filters as well as top-level filters).
fn validate_no_top_n_in_or(filters: &[Filter], tree: Option<&Tree>) -> Result<()> {
    fn collect<'t>(t: &'t Tree, out: &mut Vec<&'t str>) {
        match t {
            Tree::Leaf(r) => out.push(r.as_str()),
            Tree::Group(_, kids) => kids.iter().for_each(|k| collect(k, out)),
        }
    }
    fn walk(t: &Tree, filters: &[Filter]) -> Result<()> {
        if let Tree::Group(op, kids) = t {
            if op.eq_ignore_ascii_case("or") {
                let mut refs = Vec::new();
                collect(t, &mut refs);
                for r in refs {
                    if filters.iter().any(|f| f.reference == r && f.predicate == Predicate::TopN) {
                        return Err(record_invalid("top_n filter cannot appear inside an OR branch"));
                    }
                }
            }
            for k in kids {
                walk(k, filters)?;
            }
        }
        Ok(())
    }
    if let Some(t) = tree {
        walk(t, filters)?;
    }
    Ok(())
}

/// Validates mixed-stage `OR` tree refusals (§8.1):
/// 1. `top_n` inside any `OR` group is refused.
/// 2. A Stage-2/Stage-3 `OR` containing an unprojected (or decorated-only) semantic dimension leaf/operand is refused.
/// 3. A Stage-2/Stage-3 `OR` containing a date filter when any projection has `temporalize` is refused.
fn validate_filter_tree_stages(cx: &Cx, projections: &[Projection], filters: &[Filter], tree: Option<&Tree>) -> Result<()> {
    let Some(tree) = tree else { return Ok(()) };
    let aggs: Vec<&str> = cx.aggregates.iter().map(String::as_str).collect();
    let has_temporalize = projections.iter().any(|p| p.decorators.iter().any(|d| d.kind == DecoratorKind::Temporalize));
    // Only undecorated plain dimension projections carry the raw column value safely in Stage-2/3 ORs.
    let proj_dim_uids: Vec<&str> = projections
        .iter()
        .filter(|p| !p.is_calculation() && p.field_kind == Some(FieldKind::Dimension) && p.decorators.is_empty())
        .filter_map(|p| p.field_uid.as_deref())
        .collect();

    fn subtree_stage(t: &Tree, filters: &[Filter], projections: &[Projection], aggs: &[&str]) -> crate::FilterStage {
        match t {
            Tree::Leaf(r) => filters
                .iter()
                .find(|f| f.reference == *r)
                .map(|f| crate::filter_stage(f, projections, aggs))
                .unwrap_or(crate::FilterStage::PreAgg),
            Tree::Group(_, kids) => kids
                .iter()
                .map(|k| subtree_stage(k, filters, projections, aggs))
                .max()
                .unwrap_or(crate::FilterStage::PreAgg),
        }
    }

    fn collect_leaves<'t>(t: &'t Tree, out: &mut Vec<&'t str>) {
        match t {
            Tree::Leaf(r) => out.push(r.as_str()),
            Tree::Group(_, kids) => kids.iter().for_each(|k| collect_leaves(k, out)),
        }
    }

    fn check_sem_dim(cx: &Cx, uid: &str, has_temporalize: bool, proj_dim_uids: &[&str]) -> Result<()> {
        let fld = cx.semantic.field_by_uid(uid, Some(FieldKind::Dimension));
        let name = fld.map(|x| x.name.as_str()).unwrap_or(uid);
        if has_temporalize && fld.is_some_and(Field::is_date) {
            return Err(record_invalid(format!(
                "Date filter on '{name}' cannot appear inside a post-aggregation or post-window OR branch when the query has a temporalize projection"
            )));
        }
        if !proj_dim_uids.contains(&uid) {
            return Err(record_invalid(format!(
                "Filter on unprojected dimension '{name}' cannot appear inside a post-aggregation or post-window OR branch; project '{name}' first"
            )));
        }
        Ok(())
    }

    fn walk(
        cx: &Cx,
        t: &Tree,
        filters: &[Filter],
        projections: &[Projection],
        aggs: &[&str],
        has_temporalize: bool,
        proj_dim_uids: &[&str],
    ) -> Result<()> {
        if let Tree::Group(op, kids) = t {
            if op.eq_ignore_ascii_case("or") {
                let stage = subtree_stage(t, filters, projections, aggs);
                let mut refs = Vec::new();
                collect_leaves(t, &mut refs);
                for r in refs {
                    let Some(f) = filters.iter().find(|f| f.reference == r) else { continue };
                    if f.predicate == Predicate::TopN {
                        return Err(record_invalid("top_n filter cannot appear inside an OR branch"));
                    }
                    if stage > crate::FilterStage::PreAgg {
                        if f.target_projection.is_none() && f.field_kind == Some(FieldKind::Dimension) {
                            check_sem_dim(cx, &f.field_uid, has_temporalize, proj_dim_uids)?;
                        }
                        for op_field in [f.value_field.as_ref(), f.value_end_field.as_ref()].into_iter().flatten() {
                            if op_field.target_projection.is_none() && op_field.field_kind == FieldKind::Dimension {
                                check_sem_dim(cx, &op_field.field_uid, has_temporalize, proj_dim_uids)?;
                            }
                        }
                    }
                }
            }
            for k in kids {
                walk(cx, k, filters, projections, aggs, has_temporalize, proj_dim_uids)?;
            }
        }
        Ok(())
    }

    walk(cx, tree, filters, projections, &aggs, has_temporalize, &proj_dim_uids)
}

/// Lowers top-level `order_by` entries (`[{"field": "...", "dir": "asc"|"desc", "nulls": "first"|"last"}]`).
fn lower_query_order_by(cx: &Cx, specs: &[OrderBySpec], projections: &[Projection]) -> Result<Vec<crate::QueryOrderBy>> {
    let mut out = Vec::with_capacity(specs.len());
    for entry in specs {
        let raw = ref_text(&entry.field)?;
        let want = raw.trim().to_lowercase();
        let matched = projections
            .iter()
            .find(|p| display_alias(cx, p).trim().to_lowercase() == want)
            .or_else(|| {
                projections.iter().find(|p| {
                    !p.is_calculation()
                        && p.field_uid.as_deref().is_some_and(|u| {
                            u.eq_ignore_ascii_case(&want)
                                || cx.semantic.field_by_uid(u, p.field_kind).is_some_and(|f| f.name.trim().eq_ignore_ascii_case(&want))
                        })
                })
            })
            .ok_or_else(|| {
                record_invalid(format!(
                    "order_by: '{}' is not a projected column of the query",
                    raw.trim()
                ))
            })?;
        let dir = match entry.dir.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("asc") => OrderBy::Asc,
            Some("desc") => OrderBy::Desc,
            Some(other) => return Err(invalid(format!("order_by: unknown dir '{other}' (use asc or desc)"))),
        };
        let nulls = match entry.nulls.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") => None,
            Some("first") => Some(crate::NullsOrder::First),
            Some("last") => Some(crate::NullsOrder::Last),
            Some(other) => return Err(invalid(format!("order_by: unknown nulls '{other}' (use first or last)"))),
        };
        out.push(crate::QueryOrderBy { projection_ref: matched.reference.clone(), dir, nulls });
    }
    Ok(out)
}

/// Rails `Predicatable#valid_predicates`, by the field's type.
fn predicate_allowed(field: &Field, p: Predicate) -> bool {
    use Predicate::*;
    let equality_or_null = matches!(p, Equals | DoesNotEqual | IsNull | IsNotNull);
    let list = matches!(p, TopN | InList | ExcludeList);
    let like = matches!(p, StartsWith | Contains | EndsWith | DoesNotContain | DoesNotStartWith | DoesNotEndWith);
    let range = matches!(p, Between | GreaterThan | GreaterThanOrEqualTo | LessThan | LessThanOrEqualTo);
    let number = matches!(field.data_type, Some(DataType::Integer | DataType::Decimal | DataType::Bigint));
    let date = matches!(field.data_type, Some(DataType::Date | DataType::DateTime));
    if p == Custom || equality_or_null {
        return true;
    }
    match field.data_type {
        Some(DataType::String) => list || like || p == Keyword,
        _ if number && field.kind == FieldKind::Dimension => list || range,
        _ if number => range,
        _ if date => range,
        _ => false,
    }
}

// ---- segments

fn lower_segment(cx: &Cx, s: &SegmentSpec, index: usize, query_projections: &mut Vec<Projection>) -> Result<Segment> {
    let name = s.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| format!("Segment {}", index + 1));
    let reference = format!("s{index}");
    let expanding = !s.expanding.is_empty();
    if s.keys.is_empty() && s.measures.is_empty() && s.filters.is_none() && !expanding {
        return Err(invalid(format!(
            "Segment '{name}' has no definition — a stateless spec cannot adopt a stored segment by name; give its keys, measures and filters."
        )));
    }
    if s.keys.is_empty() {
        return Err(invalid(format!(
            "Segment '{name}' needs at least one key dimension — list the member-identifying dimension UIDs under keys (e.g. keys: [\"customer-id\"])."
        )));
    }

    // Grain: keys as dimension projections, measures as measure projections.
    let mut projections = Vec::new();
    for k in &s.keys {
        let text = ref_text(k)?;
        let f = cx.resolve(&text, None).or_else(|e| match e {
            Error::Ambiguous(_) => cx.resolve(&text, Some("dimension")),
            e => Err(e),
        })?;
        if f.kind != FieldKind::Dimension {
            return Err(invalid(format!("Segment key '{text}' is a measure — list it under measures instead")));
        }
        let ordinal = projections.len() as i64;
        projections.push(segment_projection(format!("{reference}.p{ordinal}"), f, ordinal, ProjectionKind::Field, text));
    }
    for m in &s.measures {
        let text = ref_text(m)?;
        let f = cx.resolve(&text, None).or_else(|e| match e {
            Error::Ambiguous(_) => cx.resolve(&text, Some("measure")),
            e => Err(e),
        })?;
        if f.kind != FieldKind::Measure {
            return Err(invalid(format!("Segment measure '{text}' is a dimension — list it under keys instead")));
        }
        let ordinal = projections.len() as i64;
        projections.push(segment_projection(format!("{reference}.p{ordinal}"), f, ordinal, ProjectionKind::Field, text));
    }

    let mut links = Vec::new();
    let mut pair_dedupe = PairDedupe::Neq;
    if expanding {
        if s.mode.is_some() {
            return Err(invalid(format!("Segment '{name}' is expanding — use join: inner|left instead of mode")));
        }
        if !s.apply_to.is_empty() {
            return Err(invalid(format!(
                "Segment '{name}' is expanding — apply_to is not supported; it always constrains the whole query"
            )));
        }
        let mode = match s.join.as_deref().map(|j| j.trim().to_lowercase()).as_deref() {
            None | Some("") | Some("inner") => LinkMode::ExpandInner,
            Some("left") => LinkMode::ExpandLeft,
            Some(other) => return Err(invalid(format!("Unknown join '{other}' on expanding segment '{name}' — use inner or left"))),
        };
        pair_dedupe = match s.pair_dedupe.as_deref().map(|p| p.trim().to_lowercase()).as_deref() {
            None | Some("") | Some("neq") => PairDedupe::Neq,
            Some("lt") => PairDedupe::Lt,
            Some("none") => PairDedupe::None,
            Some(other) => {
                return Err(invalid(format!("Unknown pair_dedupe '{other}' on expanding segment '{name}' — use neq, lt or none")))
            }
        };
        let first_key = projections[0].source_ref.clone().unwrap_or_default();
        let key_name = cx
            .semantic
            .field_by_uid(projections[0].field_uid.as_deref().unwrap_or(""), Some(FieldKind::Dimension))
            .map(|f| f.name.clone())
            .unwrap_or(first_key);
        for e in &s.expanding {
            let text = ref_text(&e.field)?;
            let f = cx.resolve(&text, None).or_else(|err| match err {
                Error::Ambiguous(_) => cx.resolve(&text, Some("dimension")),
                err => Err(err),
            })?;
            if f.kind != FieldKind::Dimension {
                return Err(invalid(format!("Expanding field '{text}' on segment '{name}' is a measure — only dimensions expand")));
            }
            // The definition on the segment, and its carried copy on the query.
            let ordinal = projections.len() as i64;
            let mut definition = segment_projection(format!("{reference}.p{ordinal}"), f, ordinal, ProjectionKind::Expansion, text.clone());
            definition.axis = "expansion".into();
            let definition_ref = definition.reference.clone();
            projections.push(definition);

            let carried_ordinal = query_projections.iter().filter_map(|p| p.ordinal).max().map(|m| m + 1).unwrap_or(0);
            let alias = e.alias.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| format!("{} (same {})", f.name, key_name));
            let mut carried =
                segment_projection(format!("p{}", query_projections.len()), f, carried_ordinal, ProjectionKind::Expansion, text);
            carried.alias = Some(alias);
            carried.parent = Some(definition_ref);
            query_projections.push(carried);
        }
        links.push(Link { mode, target: LinkTarget::Query, rank: 0 });
    } else {
        if s.join.is_some() {
            return Err(invalid(format!("join applies only to expanding segments — segment '{name}' has no expanding dimensions")));
        }
        let mode = match s.mode.as_deref().map(|m| m.trim().to_lowercase()).as_deref() {
            None | Some("") | Some("include") => LinkMode::IncludeIn,
            Some("exclude") => LinkMode::ExcludeFrom,
            Some(other) => return Err(invalid(format!("Unknown segment mode '{other}' — use include or exclude"))),
        };
        if s.apply_to.is_empty() {
            links.push(Link { mode, target: LinkTarget::Query, rank: 0 });
        } else {
            for (rank, target) in s.apply_to.iter().enumerate() {
                let p = measure_projection_for(cx, query_projections, target)?;
                links.push(Link { mode, target: LinkTarget::Projection(p.reference.clone()), rank: rank as i64 });
            }
        }
    }

    let (filters, filter_tree) = lower_filters(cx, s.filters.as_ref(), &format!("{reference}."), None)?;
    validate_no_top_n_in_or(&filters, filter_tree.as_ref())?;

    Ok(Segment {
        reference,
        expanding,
        name: Some(name),
        limit: None,
        db_settings: Attrs::new(),
        hints: vec![],
        filter_tree,
        projections,
        filters,
        links,
        pair_dedupe,
        rank: index as i64,
    })
}

fn segment_projection(reference: String, f: &Field, ordinal: i64, kind: ProjectionKind, source: String) -> Projection {
    Projection {
        reference,
        kind,
        field_uid: Some(f.uid.clone()),
        field_kind: Some(f.kind),
        alias: None,
        ordinal: Some(ordinal),
        axis: "row".into(),
        hidden: false,
        order_by: None,
        sql: None,
        calc_kind: None,
        calculation_data_type: None,
        dimension_refs: vec![],
        measure_refs: vec![],
        projection_refs: vec![],
        format: None,
        display_type: None,
        decorators: vec![],
        parent: None,
        is_static: false,
        filters: vec![],
        filter_tree: None,
        override_filters: false,
        lod: None,
        source_ref: Some(source),
    }
}

/// `[old]` becomes `[new]` wherever the formula writes it, in any case.
fn rename_ref(sql: &str, old: &str, new: &str) -> String {
    let re = Regex::new(&format!(r"(?i)\[\s*{}\s*\]", regex::escape(old.trim()))).expect("escaped reference");
    re.replace_all(sql, format!("[{new}]").as_str()).into_owned()
}

/// The "Did you mean" tail of a not-found error, or empty.
fn did_you_mean_suffix(e: &Error) -> String {
    match e {
        Error::NotFound(m) | Error::Ambiguous(m) => m.find(" Did you mean").map(|i| m[i..].to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Rails `Spec#measure_projection_for`: an `apply_to` ref names a measure
/// projection of the consuming query, by alias first, then by field uid.
fn measure_projection_for<'p>(cx: &Cx, projections: &'p [Projection], reference: &str) -> Result<&'p Projection> {
    if reference.trim().is_empty() {
        return Err(invalid("apply_to: references must be non-empty strings"));
    }
    let candidates: Vec<&Projection> = projections.iter().filter(|p| segment_targetable(p)).collect();
    let mut matches: Vec<&Projection> = candidates.iter().copied().filter(|p| alias_matches(cx, p, reference)).collect();
    if matches.is_empty() {
        // Rails `resolve_target_ref`: a measure's name or uid becomes its uid
        // before matching; a ref that is no field is tried as written.
        let uid = match resolve_field(cx.semantic, reference, Some("measure")) {
            Ok(f) => f.uid.to_lowercase(),
            Err(_) => reference.split('@').next().unwrap_or("").trim().to_lowercase(),
        };
        matches = candidates
            .iter()
            .copied()
            .filter(|p| !p.is_calculation() && p.field_uid.as_deref().map(|u| u.to_lowercase()) == Some(uid.clone()))
            .collect();
    }
    match matches.len() {
        0 => {
            let handles: Vec<String> = candidates.iter().map(|p| display_alias(cx, p)).collect();
            let available = if handles.is_empty() {
                " — the target has no measure projections".to_string()
            } else {
                format!(" (measure projections: {})", handles.join(", "))
            };
            Err(invalid(format!(
                "apply_to: no measure projection matches '{reference}'{available}. Reference one of those verbatim, or set an alias on the projection to constrain."
            )))
        }
        1 => Ok(matches[0]),
        _ => {
            Err(invalid(format!("apply_to: '{reference}' matches multiple projections — set an alias on the one to constrain and use it")))
        }
    }
}

/// A plain measure, or an `Aggregate`/`PostAgg` calculation.
fn segment_targetable(p: &Projection) -> bool {
    p.is_measure_like()
}

// --------------------------------------------------------------- to_spec

impl Query {
    /// The spec form of a typed query: what the API returns and what a
    /// stored query re-applies from. Carried expansion columns are declared
    /// by their segment's `expanding` entry, statics are engine-internal,
    /// and a segment whose links the flat shape cannot express (mixed
    /// modes, no links) is left out, as in Rails.
    pub fn to_spec(&self) -> Spec {
        let mut projections: Vec<&Projection> = self.projections.iter().filter(|p| !p.is_static && !p.is_carried()).collect();
        projections.sort_by_key(|p| p.ordinal);
        Spec {
            name: self.name.clone(),
            description: None,
            classification: None,
            limit: self.limit,
            projections: projections.iter().map(|p| projection_spec(p, &self.projections)).collect(),
            calculations: vec![],
            filters: filters_spec(&self.filters, self.filter_tree.as_ref(), &self.projections),
            segments: self.segments.iter().filter_map(|s| segment_spec(self, s)).collect(),
            view: None,
            db_settings: if self.db_settings.is_empty() { None } else { Some(self.db_settings.clone()) },
            hints: self.hints.clone(),
            // `"rollup"` comes back as the lists it stood for.
            totals: if self.totals.is_empty() { None } else { Some(Value::Array(self.totals.iter().map(|l| json!(l.names)).collect())) },
            order_by: self
                .order_by
                .iter()
                .filter_map(|ob| {
                    let p = self.projections.iter().find(|p| p.reference == ob.projection_ref)?;
                    let field = p.alias.clone().or_else(|| p.field_uid.clone())?;
                    Some(OrderBySpec {
                        field: Value::String(field),
                        dir: Some(ob.dir.sql().to_string()),
                        nulls: ob.nulls.map(|n| n.as_str().to_string()),
                    })
                })
                .collect(),
        }
    }
}

fn projection_spec(p: &Projection, all_projs: &[Projection]) -> ProjectionSpec {
    let mut spec = ProjectionSpec {
        alias: p.alias.clone(),
        axis: Some(p.axis.clone()).filter(|a| a != "row"),
        order_by: p.order_by.map(|o| o.sql().to_string()),
        format: p.format.clone(),
        display_type: p.display_type.clone(),
        hidden: if p.hidden { Some(true) } else { None },
        decorators: p.decorators.iter().map(|d| decorator_spec_in(d, all_projs)).collect(),
        filters: filters_spec(&p.filters, p.filter_tree.as_ref(), &[]),
        override_filters: p.override_filters,
        lod: p.lod.as_ref().map(lod_spec),
        ..Default::default()
    };
    if p.is_calculation() {
        spec.calculation = true;
        spec.sql = p.sql.clone();
        spec.data_type = p.calculation_data_type.clone();
    } else {
        spec.field = p.field_uid.clone().map(Value::String);
        // A dimension and a measure may share a uid; the kind keeps the
        // reference unambiguous when it is read back.
        spec.field_type = p.field_kind.map(|k| match k {
            FieldKind::Dimension => "Semantic::Dimension".to_string(),
            FieldKind::Measure => "Semantic::Measure".to_string(),
        });
    }
    spec
}

fn unresolve_proj_ref(raw: &str, all_projs: &[Projection]) -> String {
    if let Some(pref) = raw.strip_prefix("proj:") {
        if let Some(p) = all_projs.iter().find(|p| p.reference == pref) {
            if let Some(a) = &p.alias {
                return a.clone();
            }
            if let Some(u) = &p.field_uid {
                return u.clone();
            }
        }
    }
    raw.to_string()
}

fn decorator_spec(d: &Decorator) -> DecoratorSpec {
    decorator_spec_in(d, &[])
}

fn decorator_spec_in(d: &Decorator, all_projs: &[Projection]) -> DecoratorSpec {
    let defaults = decorator_defaults(d.kind);
    let attrs: Attrs = d
        .attrs
        .iter()
        .filter(|(k, v)| !v.is_null() && k.as_str() != "type" && !DECORATOR_NOISE.contains(&k.as_str()) && defaults.get(*k) != Some(*v))
        .map(|(k, v)| {
            let mapped = if k == "partition_refs" {
                match v {
                    Value::Array(items) => Value::Array(
                        items
                            .iter()
                            .map(|it| match it {
                                Value::String(s) => Value::String(unresolve_proj_ref(s, all_projs)),
                                other => other.clone(),
                            })
                            .collect(),
                    ),
                    other => other.clone(),
                }
            } else if k == "order_by" {
                match v {
                    Value::Object(map) => Value::Object(
                        map.iter()
                            .map(|(mk, mv)| (unresolve_proj_ref(mk, all_projs), mv.clone()))
                            .collect(),
                    ),
                    Value::Array(items) => Value::Array(
                        items
                            .iter()
                            .map(|it| match it {
                                Value::Object(obj) => {
                                    let mut o = obj.clone();
                                    if let Some(Value::String(f)) = o.get("field") {
                                        o.insert("field".into(), Value::String(unresolve_proj_ref(f, all_projs)));
                                    }
                                    Value::Object(o)
                                }
                                other => other.clone(),
                            })
                            .collect(),
                    ),
                    other => other.clone(),
                }
            } else {
                v.clone()
            };
            (k.clone(), mapped)
        })
        .collect();
    DecoratorSpec { kind: decorator_type_key(d.kind).to_string(), attrs }
}

fn filter_leaf_spec(f: &Filter, projections: &[Projection]) -> Value {
    let field_type = if f.target_projection.is_some() {
        Some("alias".to_string())
    } else {
        f.field_kind.map(|k| match k {
            FieldKind::Dimension => "Semantic::Dimension".to_string(),
            FieldKind::Measure => "Semantic::Measure".to_string(),
        })
    };
    let top_n_measure = if let Some(pref) = &f.top_n_measure_proj {
        projections
            .iter()
            .find(|p| p.reference == *pref)
            .and_then(|p| p.alias.clone().or_else(|| p.field_uid.clone()))
            .map(Value::String)
    } else if let Some(uid) = &f.top_n_measure {
        let collides = projections.iter().any(|p| {
            p.alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(uid))
                && (p.is_calculation() || !p.decorators.is_empty() || p.is_filtered() || p.has_lod())
        });
        Some(Value::String(if collides { format!("{uid}@m") } else { uid.clone() }))
    } else {
        None
    };
    let leaf = FilterLeafSpec {
        field: Value::String(if f.target_projection.is_some() {
            f.source_ref.clone().unwrap_or_else(|| f.field_uid.clone())
        } else {
            f.field_uid.clone()
        }),
        field_type,
        predicate: f.predicate.name().to_string(),
        value: f.filter_value.clone().map(Value::String),
        value_end: f.filter_value_end.clone().map(Value::String),
        top_n_measure,
        value_field: f.value_field.as_ref().map(|o| operand_spec(o, projections)),
        value_end_field: f.value_end_field.as_ref().map(|o| operand_spec(o, projections)),
        partition_by: f.partition_by.iter().cloned().map(Value::String).collect(),
        direction: f.top_n_direction.map(|d| d.sql().to_string()),
        with_ties: f.top_n_with_ties,
    };
    serde_json::to_value(leaf).expect("filter serializes")
}

/// An operand as a reference that reads back to the same field or projection alias.
fn operand_spec(o: &crate::query::Operand, projections: &[Projection]) -> Value {
    if let Some(pref) = &o.target_projection {
        if let Some(p) = projections.iter().find(|p| p.reference == *pref) {
            if let Some(alias) = &p.alias {
                return Value::String(alias.clone());
            }
        }
        return Value::String(o.field_uid.clone());
    }
    let suffix = match o.field_kind {
        FieldKind::Dimension => "d",
        FieldKind::Measure => "m",
    };
    Value::String(format!("{}@{suffix}", o.field_uid))
}

/// A flat AND of every filter serializes as an array in ordinal order;
/// anything else as the `{and:/or:}` tree.
fn filters_spec(filters: &[Filter], tree: Option<&Tree>, projections: &[Projection]) -> Option<Value> {
    if filters.is_empty() {
        return None;
    }
    let flat = match tree {
        None => true,
        Some(Tree::Group(op, kids)) => op == "and" && kids.iter().all(|k| matches!(k, Tree::Leaf(_))) && kids.len() == filters.len(),
        Some(_) => false,
    };
    if flat {
        let mut sorted: Vec<&Filter> = filters.iter().collect();
        sorted.sort_by_key(|f| f.ordinal);
        return Some(Value::Array(sorted.iter().map(|f| filter_leaf_spec(f, projections)).collect()));
    }
    fn node(t: &Tree, filters: &[Filter], projections: &[Projection]) -> Option<Value> {
        match t {
            Tree::Leaf(r) => filters.iter().find(|f| &f.reference == r).map(|f| filter_leaf_spec(f, projections)),
            Tree::Group(op, kids) => Some(json!({ op: kids.iter().filter_map(|k| node(k, filters, projections)).collect::<Vec<_>>() })),
        }
    }
    node(tree?, filters, projections)
}

fn segment_spec(query: &Query, s: &Segment) -> Option<SegmentSpec> {
    if s.links.is_empty() {
        return None;
    }
    let keys: Vec<Value> = s
        .projections
        .iter()
        .filter(|p| p.kind == ProjectionKind::Field && p.field_kind == Some(FieldKind::Dimension))
        .filter_map(|p| p.field_uid.clone())
        .map(Value::String)
        .collect();
    let measures: Vec<Value> = s
        .projections
        .iter()
        .filter(|p| p.kind == ProjectionKind::Field && p.field_kind == Some(FieldKind::Measure))
        .filter_map(|p| p.field_uid.clone())
        .map(Value::String)
        .collect();
    let filters = filters_spec(&s.filters, s.filter_tree.as_ref(), &[]);
    if s.expanding {
        let link = s.links.iter().find(|l| l.target == LinkTarget::Query).or_else(|| s.links.first())?;
        let expanding = s
            .projections
            .iter()
            .filter(|p| p.is_expansion() && p.parent.is_none())
            .map(|def| ExpandingSpec {
                field: Value::String(def.field_uid.clone().unwrap_or_default()),
                alias: query
                    .projections
                    .iter()
                    .find(|c| c.is_carried() && c.parent.as_deref() == Some(&def.reference))
                    .and_then(|c| c.alias.clone()),
            })
            .collect();
        return Some(SegmentSpec {
            name: s.name.clone(),
            join: (link.mode == LinkMode::ExpandLeft).then(|| "left".to_string()),
            keys,
            expanding,
            measures,
            filters,
            pair_dedupe: match s.pair_dedupe {
                PairDedupe::Neq => None,
                PairDedupe::Lt => Some("lt".into()),
                PairDedupe::None => Some("none".into()),
            },
            ..Default::default()
        });
    }
    let mut modes: Vec<LinkMode> = s.links.iter().map(|l| l.mode).collect();
    modes.sort();
    modes.dedup();
    if modes.len() != 1 {
        return None;
    }
    let whole_query = s.links.iter().any(|l| l.target == LinkTarget::Query);
    let apply_to = if whole_query {
        vec![]
    } else {
        s.links
            .iter()
            .filter_map(|l| match &l.target {
                LinkTarget::Projection(r) => query.projections.iter().find(|p| &p.reference == r),
                LinkTarget::Query => None,
            })
            .map(|p| p.alias.clone().or_else(|| p.field_uid.clone()).unwrap_or_default())
            .collect()
    };
    Some(SegmentSpec {
        name: s.name.clone(),
        mode: Some(match modes[0] {
            LinkMode::ExcludeFrom => "exclude".to_string(),
            _ => "include".to_string(),
        }),
        keys,
        measures,
        filters,
        apply_to,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_hints_follow_rails_spellings() {
        assert_eq!(kind_hint(Some("Semantic::Dimension")), Some(FieldKind::Dimension));
        assert_eq!(kind_hint(Some("d")), Some(FieldKind::Dimension));
        assert_eq!(kind_hint(Some("dim")), Some(FieldKind::Dimension));
        assert_eq!(kind_hint(Some("Semantic::Measure")), Some(FieldKind::Measure));
        assert_eq!(kind_hint(Some("m")), Some(FieldKind::Measure));
        assert_eq!(kind_hint(Some("")), None);
        assert_eq!(kind_hint(None), None);
    }

    #[test]
    fn filter_spec_shapes() {
        let flat = parse_filters(&json!([{ "field": "a", "predicate": "equals", "value": "x" }])).unwrap().unwrap();
        assert!(matches!(flat, FilterNodeSpec::Group(ref op, ref kids) if op == "and" && kids.len() == 1));
        let tree = parse_filters(&json!({ "or": [{ "field": "a", "predicate": "equals", "filter_value": "x" }, { "and": [] }] }))
            .unwrap()
            .unwrap();
        assert!(matches!(tree, FilterNodeSpec::Group(ref op, ref kids) if op == "or" && kids.len() == 2));
        assert!(parse_filters(&json!([{ "and": [] }])).is_err());
        assert!(parse_filters(&json!({ "xor": [] })).is_err());
    }

    /// The `class` on an error is a contract: callers switch on it, the
    /// OpenAPI publishes it, and `zsql` prints it. Pin the set so a rename
    /// is a deliberate act with a failing test, not a silent break.
    #[test]
    fn error_classes_are_0sqls_own() {
        assert_eq!(Error::NotFound(String::new()).error_class(), "FieldNotFound");
        assert_eq!(Error::Ambiguous(String::new()).error_class(), "FieldAmbiguous");
        assert_eq!(Error::Invalid(String::new()).error_class(), "InvalidSpec");
        assert_eq!(Error::RecordInvalid(String::new()).error_class(), "InvalidValue");
        // Nothing here may name a framework we are not.
        for class in ["FieldNotFound", "FieldAmbiguous", "InvalidSpec", "InvalidValue"] {
            assert!(!class.contains("ActiveRecord") && !class.contains("::"), "{class}");
        }
    }

    /// A decorator attribute that is set but not one of the choices is a
    /// different failure from one that is missing, and says so.
    #[test]
    fn unknown_enum_value_is_not_reported_as_missing() {
        let dec = |kind: &str, key: &str, value: Value| {
            let mut attrs = Attrs::new();
            attrs.insert(key.into(), value);
            lower_decorator(&DecoratorSpec { kind: kind.into(), attrs }, None, "Contact Date").unwrap_err().to_string()
        };
        assert_eq!(
            dec("truncate", "grain", json!("fortnight")),
            "Validation failed: unknown grain \"fortnight\"; use raw, millisecond, second, minute, hour, day, week, month, quarter or year (truncate on Contact Date)"
        );
        assert_eq!(
            dec("extract", "extract", json!("fortnight")),
            "Validation failed: unknown extract \"fortnight\"; use minute, hour, day_of_month, day_of_week, day_of_year, week_of_year, month, quarter, year, day_name, month_name or year_month (extract on Contact Date)"
        );
        assert_eq!(
            dec("window", "mode", json!("sliding")),
            "Validation failed: unknown mode \"sliding\"; use moving or running (window on Contact Date)"
        );
        assert_eq!(
            dec("temporalize", "transform", json!("decade_over_decade")),
            "Validation failed: unknown transform \"decade_over_decade\"; use year_over_year, quarter_over_quarter, month_over_month, week_over_week or day_over_day (temporalize on Contact Date)"
        );
        // Absent keeps the wording Rails' own validations use.
        assert_eq!(dec("truncate", "grain", Value::Null), "Validation failed: Grain must be set (Contact Date)");
        assert_eq!(dec("extract", "extract", Value::Null), "Validation failed: Extract must be set (Contact Date)");
        assert_eq!(dec("window", "mode", Value::Null), "Validation failed: Mode must be moving or running (Contact Date)");
    }
}
