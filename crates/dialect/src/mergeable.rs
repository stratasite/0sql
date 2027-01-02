//! Columns that store a mergeable state rather than a value: a sketch
//! (HLL, Theta, t-digest) or an aggregate state, and the SQL that merges
//! the rows a query groups together and reads the answer.
//!
//! Two sources, both in the dialect's settings:
//!
//! - `mergeable_types`: stored types, matched against the catalog's data
//!   type (`COMPLEX<HLLSketch>`, `hll`, `HyperLogLog`), each with its kind
//!   and a `read` template over `@exp` (and `@level` for a quantile);
//! - `aggregate_function_states` and `simple_aggregate_functions`: the
//!   ClickHouse shapes `AggregateFunction(f(params), T)`, read with
//!   `fMerge(params)(col)`, and `SimpleAggregateFunction(f, T)`, read with
//!   `f(col)`. Parsed rather than listed: the function and its parameters
//!   are in the type itself.

use serde_yaml::Value;

/// What a mergeable column is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    /// A distinct count.
    Distinct,
    /// A quantile at `@level` (0.5 for the median).
    Quantile,
    /// An ordinary measure whose state merges: `sumMerge`, a simple `sum`.
    Measure,
    /// A value to group by: ClickHouse's simple `any` and `anyLast`.
    Dimension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mergeable {
    pub kind: MergeKind,
    /// The SQL over `@exp`, the column, and for a quantile `@level`.
    pub read: String,
    /// Whether the answer is an estimate: true for a sketch, false for
    /// ClickHouse's `uniqExact` or a summed state.
    pub approximate: bool,
    /// What the column holds, in a few words: "an HLL sketch".
    pub what: String,
    /// The type of the value inside, when the type says (ClickHouse's `T`).
    pub value_type: Option<String>,
}

impl Mergeable {
    /// The read with the column, and for a quantile its level, filled in.
    pub fn render(&self, column: &str, level: Option<f64>) -> String {
        let level = level.map(|l| l.to_string()).unwrap_or_default();
        self.read.replace("@level", &level).replace("@exp", column)
    }
}

/// A type as matched: lower-cased, no whitespace, no schema in front of a
/// plain name (`public.hll` is `hll`).
fn normal(t: &str) -> String {
    let t: String = t.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase();
    if t.contains(['<', '(']) {
        return t;
    }
    t.rsplit('.').next().unwrap_or(&t).to_string()
}

/// `mergeable_types`: whole type, or the name before `(` for an entry that
/// gives none (`qdigest` matches `qdigest(double)`).
pub(crate) fn from_types(settings: &Value, data_type: &str) -> Option<Mergeable> {
    let Value::Sequence(rows) = settings else { return None };
    let have = normal(data_type);
    let head = have.split(['(', '<']).next().unwrap_or(&have).to_string();
    rows.iter().find_map(|row| {
        let want = normal(row.get("type")?.as_str()?);
        let hit = want == have || (!want.contains(['(', '<']) && want == head);
        if !hit {
            return None;
        }
        let kind = match row.get("kind")?.as_str()? {
            "distinct" => MergeKind::Distinct,
            "quantile" => MergeKind::Quantile,
            "measure" => MergeKind::Measure,
            _ => return None,
        };
        Some(Mergeable {
            kind,
            read: row.get("read")?.as_str()?.to_string(),
            approximate: row.get("approximate").and_then(Value::as_bool).unwrap_or(kind != MergeKind::Measure),
            what: row.get("what").and_then(Value::as_str).unwrap_or("a sketch").to_string(),
            value_type: None,
        })
    })
}

/// The top-level, comma-separated arguments of `Name(...)`, or `None`
/// when `t` is not a call of `name`.
fn arguments<'a>(t: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let t = t.trim();
    let open = t.find('(')?;
    if !t[..open].trim().eq_ignore_ascii_case(name) || !t.ends_with(')') {
        return None;
    }
    let inner = &t[open + 1..t.len() - 1];
    let (mut out, mut depth, mut start) = (Vec::new(), 0i32, 0);
    for (i, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(inner[start..].trim());
    Some(out)
}

fn listed(settings: Option<&Value>, key: &str, name: &str) -> bool {
    settings
        .and_then(|s| s.get(key))
        .and_then(Value::as_sequence)
        .is_some_and(|names| names.iter().filter_map(Value::as_str).any(|n| n.eq_ignore_ascii_case(name)))
}

/// `AggregateFunction([version,] f[(params)], T...)`. A version comes first
/// on some ClickHouse releases (`AggregateFunction(1, uniq, String)`).
pub(crate) fn from_states(states: Option<&Value>, simple: Option<&Value>, data_type: &str) -> Option<Mergeable> {
    if let Some(mut args) = arguments(data_type, "AggregateFunction") {
        if args.first().is_some_and(|a| !a.is_empty() && a.chars().all(|c| c.is_ascii_digit())) {
            args.remove(0);
        }
        let function = *args.first()?;
        let (name, params) = match function.find('(') {
            Some(i) => (function[..i].trim(), &function[i..]),
            None => (function, ""),
        };
        let value_type = args.get(1).map(|t| t.to_string());
        let exact = name.to_lowercase().contains("exact");
        let (kind, read, what) = if listed(states, "distinct", name) {
            // Parameters that shape the state are repeated: `uniqCombined(17)`
            // is read with `uniqCombinedMerge(17)`, and refused without.
            (MergeKind::Distinct, format!("{name}Merge{params}(@exp)"), format!("a {name} state"))
        } else if listed(states, "quantile", name) {
            // The level is not part of a quantile's state: one built at 0.5
            // answers 0.95.
            (MergeKind::Quantile, format!("{name}Merge(@level)(@exp)"), format!("a {name} state"))
        } else if listed(states, "measure", name) {
            (MergeKind::Measure, format!("{name}Merge{params}(@exp)"), format!("a {name} state"))
        } else {
            return None;
        };
        let approximate = matches!(kind, MergeKind::Distinct | MergeKind::Quantile) && !exact;
        return Some(Mergeable { kind, read, approximate, what, value_type });
    }
    if let Some(args) = arguments(data_type, "SimpleAggregateFunction") {
        let name = *args.first()?;
        let value_type = args.get(1).map(|t| t.to_string());
        let (kind, read) = if listed(simple, "measure", name) {
            (MergeKind::Measure, format!("{name}(@exp)"))
        } else if listed(simple, "dimension", name) {
            (MergeKind::Dimension, "@exp".to_string())
        } else {
            return None;
        };
        return Some(Mergeable { kind, read, approximate: false, what: format!("a simple {name}"), value_type });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Dialects;

    fn read(adapter: &str, data_type: &str) -> Option<(MergeKind, String, bool)> {
        let d = Dialects::builtin().get(adapter).unwrap();
        d.mergeable(data_type).map(|m| (m.kind, m.render("c", Some(0.95)), m.approximate))
    }

    /// The catalog strings as Druid 33, ClickHouse 26.12 and Trino report them.
    #[test]
    fn stored_types_read_as_their_warehouse_merges_them() {
        use MergeKind::*;
        assert_eq!(read("druid", "COMPLEX<HLLSketch>"), Some((Distinct, "APPROX_COUNT_DISTINCT_DS_HLL(c)".into(), true)));
        assert_eq!(read("druid", "COMPLEX<thetaSketch>"), Some((Distinct, "APPROX_COUNT_DISTINCT_DS_THETA(c)".into(), true)));
        assert_eq!(read("druid", "COMPLEX<quantilesDoublesSketch>"), Some((Quantile, "APPROX_QUANTILE_DS(c, 0.95)".into(), true)));
        assert_eq!(read("trino", "HyperLogLog"), Some((Distinct, "cardinality(merge(c))".into(), true)));
        assert_eq!(read("trino", "qdigest(double)"), Some((Quantile, "value_at_quantile(merge(c), 0.95)".into(), true)));
        assert_eq!(read("postgres", "hll"), Some((Distinct, "hll_cardinality(hll_union_agg(c))".into(), true)));
        assert_eq!(read("postgres", "public.hll"), Some((Distinct, "hll_cardinality(hll_union_agg(c))".into(), true)));
        assert_eq!(read("redshift", "HLLSKETCH"), Some((Distinct, "HLL_CARDINALITY(HLL_COMBINE(c))".into(), true)));
        // A type that says nothing is not one.
        assert_eq!(read("druid", "VARCHAR"), None);
        assert_eq!(read("trino", "varbinary"), None);
        assert_eq!(read("snowflake", "BINARY"), None);
        // A type name from another warehouse means nothing here.
        assert_eq!(read("postgres", "COMPLEX<HLLSketch>"), None);
    }

    #[test]
    fn clickhouse_states_are_parsed_from_the_type() {
        use MergeKind::*;
        // A state version can come first.
        assert_eq!(read("clickhouse", "AggregateFunction(1, uniq, String)"), Some((Distinct, "uniqMerge(c)".into(), true)));
        assert_eq!(read("clickhouse", "AggregateFunction(uniqHLL12, String)"), Some((Distinct, "uniqHLL12Merge(c)".into(), true)));
        // Parameters that shape the state are repeated.
        assert_eq!(
            read("clickhouse", "AggregateFunction(uniqCombined(17), String)"),
            Some((Distinct, "uniqCombinedMerge(17)(c)".into(), true))
        );
        assert_eq!(read("clickhouse", "AggregateFunction(uniqExact, String)"), Some((Distinct, "uniqExactMerge(c)".into(), false)));
        // A quantile's level is the query's, whatever the state was built at.
        assert_eq!(
            read("clickhouse", "AggregateFunction(quantileTDigest(0.5), Float64)"),
            Some((Quantile, "quantileTDigestMerge(0.95)(c)".into(), true))
        );
        assert_eq!(read("clickhouse", "AggregateFunction(sum, Float64)"), Some((Measure, "sumMerge(c)".into(), false)));
        assert_eq!(read("clickhouse", "SimpleAggregateFunction(sum, Float64)"), Some((Measure, "sum(c)".into(), false)));
        assert_eq!(read("clickhouse", "SimpleAggregateFunction(anyLast, String)"), Some((Dimension, "c".into(), false)));
        // A state nothing here knows how to read stays unread.
        assert_eq!(read("clickhouse", "AggregateFunction(groupArray, String)"), None);
        assert_eq!(read("clickhouse", "String"), None);
        let d = Dialects::builtin().get("clickhouse").unwrap();
        assert_eq!(d.mergeable("AggregateFunction(1, uniq, String)").unwrap().value_type.as_deref(), Some("String"));
    }
}
