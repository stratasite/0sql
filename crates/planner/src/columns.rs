//! The statement's result columns, in SELECT order, with what a client
//! needs to show them: the field each one is, its type, its grain, and
//! its format and display type. The planner reads none of the last two;
//! it only works out which apply. See docs/presentation.md.

use serde::Serialize;
use serde_json::{json, Value};
use zsql_semantic::FieldKind;
use zsql_spec::DecoratorKind;

use crate::dag::{Graph, Warning};
use crate::decompose::SYNTHETIC_MEASURE;

#[derive(Debug, Clone, Serialize)]
pub struct Column {
    /// As the statement names it, and as a template's slot reads it.
    pub name: String,
    /// `dimension` or `measure`.
    pub kind: &'static str,
    /// The model's field; absent for a calculation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_uid: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub calculation: bool,
    /// The model's data type, or a calculation's; absent when a decorator
    /// made the value something else, as an extracted weekday is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    /// A truncated date's grain, so a client can pick a pattern for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grain: Option<String>,
    /// What an extracted date part is: `month_name`, `day_of_week`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    /// Where the format came from: `projection`, `decorator`, `field`,
    /// or `default`, guessed from the type. Absent with no format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_type: Option<Value>,
    /// The field's `geo`: what place the value is, for a map. Gone when a
    /// decorator makes the value something else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geo: Option<Value>,
    /// Carried for another column's template, or for the client's own
    /// use, and not shown.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The field's value as it is, no decorator on it: a column another
    /// column's `geo` may name as its parent.
    #[serde(skip)]
    pub plain: bool,
}

/// A window function whose value counts rows, not the measure.
const COUNTS: [&str; 5] = ["rank", "dense_rank", "row_number", "ntile", "count"];
/// One whose value is a share of the rows.
const SHARES: [&str; 2] = ["percent_rank", "cume_dist"];

/// What a decorator makes of the field's value for showing it: kept, a
/// share (shown as a percent), a count of rows (a whole number), or
/// another thing with no format of its own.
enum Becomes {
    Same,
    Share,
    Count,
    Other,
}

fn becomes(kind: DecoratorKind, d: &zsql_spec::Decorator) -> Becomes {
    match kind {
        DecoratorKind::Truncate | DecoratorKind::Customize => Becomes::Same,
        DecoratorKind::Extract => Becomes::Other,
        DecoratorKind::Contribute => Becomes::Share,
        DecoratorKind::Temporalize if d.bool("percent_change", false) => Becomes::Share,
        DecoratorKind::Temporalize => Becomes::Same,
        DecoratorKind::Window => match d.str("function").unwrap_or("") {
            f if COUNTS.contains(&f) => Becomes::Count,
            f if SHARES.contains(&f) => Becomes::Share,
            _ => Becomes::Same,
        },
    }
}

/// `date:short` and `datetime:short`, as the checked shape writes them.
const DATE: &str = "%b %d, %Y";
const DATETIME: &str = "%b %d, %Y %I:%M %p";

/// A format for a column nothing gave one, from its type: a whole
/// number with a separator for a count or a sum, two places for a
/// decimal, a date at its grain. An integer dimension is left alone, as
/// it is likely an id or a year; text, booleans and bytes too.
fn guessed(kind: &str, data_type: Option<&str>, grain: Option<&str>) -> Option<Value> {
    match data_type? {
        "integer" | "bigint" if kind == "measure" => Some(json!({ "type": "number", "precision": 0 })),
        "decimal" => Some(json!({ "type": "number", "precision": 2 })),
        "date" | "date_time" | "datetime" => Some(match grain {
            Some("year") => json!({ "type": "date", "pattern": "%Y" }),
            Some("quarter") => json!({ "type": "date", "pattern": "%Y Q%{quarter}" }),
            Some("month") => json!({ "type": "date", "pattern": "%b %Y" }),
            Some("week" | "day") => json!({ "type": "date", "pattern": DATE }),
            Some(_) => json!({ "type": "datetime", "pattern": DATETIME }),
            None if data_type == Some("date") => json!({ "type": "date", "pattern": DATE }),
            None => json!({ "type": "datetime", "pattern": DATETIME }),
        }),
        _ => None,
    }
}

/// The root node's projections, as its SELECT lists them.
pub(crate) fn of(graph: &Graph) -> Vec<Column> {
    let root = &graph.nodes[graph.root()];
    root.projections
        .iter()
        .map(|p| {
            // A visitor that computes a projection another way (a share
            // of the total as a calculation over a total) replaces it
            // with a static calculation and keeps the one it replaced.
            // The column is still the caller's projection.
            let origin = p.proj.source().unwrap_or_else(|| p.proj.clone());
            let def = &origin.def;
            // A lifted calculation plans as a synthetic field; it is
            // still the calculation the caller wrote.
            let field =
                origin.field.filter(|f| !f.uid.starts_with(SYNTHETIC_MEASURE) && !f.uid.starts_with(crate::decompose::SYNTHETIC_DIMENSION));
            let calculation = field.is_none();
            let kind = match (field.map(|f| f.kind), def.field_kind, def.calc_kind) {
                (Some(FieldKind::Dimension), _, _)
                | (None, Some(FieldKind::Dimension), _)
                | (None, None, Some(zsql_spec::CalcKind::Dimension)) => "dimension",
                _ => "measure",
            };
            let mut data_type = def
                .calculation_data_type
                .clone()
                .or_else(|| origin.field.and_then(|f| serde_json::to_value(f.data_type).ok()).and_then(|v| v.as_str().map(str::to_string)));
            let mut format = field.and_then(|f| f.format.clone()).map(|f| (f, "field"));
            let mut display_type = field.and_then(|f| f.display_type.clone());
            let mut geo = field.and_then(|f| f.geo.clone());
            let (mut grain, mut extract) = (None, None);
            let plain = def.decorators.is_empty() && p.local_decorators.is_empty();
            for d in def.decorators.iter().chain(p.local_decorators.iter()) {
                match d.kind {
                    DecoratorKind::Truncate => grain = d.str("grain").filter(|g| *g != "raw").map(str::to_string),
                    DecoratorKind::Extract => extract = d.str("extract").map(str::to_string),
                    _ => {}
                }
                match becomes(d.kind, d) {
                    Becomes::Same => {}
                    Becomes::Share => {
                        format = Some((json!({ "type": "percent", "precision": 1 }), "decorator"));
                        display_type = None;
                        geo = None;
                        data_type = Some("decimal".into());
                    }
                    Becomes::Count => {
                        format = Some((json!({ "type": "number", "precision": 0 }), "decorator"));
                        display_type = None;
                        geo = None;
                        data_type = Some("integer".into());
                    }
                    Becomes::Other => {
                        format = None;
                        display_type = None;
                        geo = None;
                        data_type = None;
                    }
                }
            }
            // With nothing said, one guessed from the type.
            if format.is_none() {
                format = guessed(kind, data_type.as_deref(), grain.as_deref()).map(|f| (f, "default"));
            }
            // The projection's own, last: `raw` and `none` clear.
            if let Some(f) = &def.format {
                format = (f["type"] != "raw").then(|| (f.clone(), "projection"));
            }
            if let Some(d) = &def.display_type {
                display_type = (d["type"] != "none").then(|| d.clone());
            }
            let (format, format_source) = format.unzip();
            Column {
                name: p.alias.clone(),
                kind,
                field_uid: field.map(|f| f.uid.clone()),
                calculation,
                data_type,
                grain,
                extract,
                format,
                format_source,
                display_type,
                geo,
                hidden: def.hidden,
                plain,
            }
        })
        .collect()
}

/// A column's `geo` that names its parent by a dimension says which
/// column of this result holds it: `country: {"column", "coding"}` in
/// place of `country_field`, `state` in place of `state_field`. A parent
/// the query does not project is dropped, with a warning saying to
/// project it; the engine adds no column the caller did not ask for.
pub(crate) fn link_geo(columns: &mut [Column]) -> Vec<Warning> {
    let mut warnings = Vec::new();
    let found: Vec<Vec<(String, Option<String>)>> = columns
        .iter()
        .map(|c| {
            let Some(geo) = &c.geo else { return vec![] };
            zsql_semantic::presentation::GEO_PARENTS
                .iter()
                .filter_map(|(key, _, _)| {
                    let uid = geo.get(*key)?.get("uid")?.as_str()?;
                    let at = columns.iter().find(|p| p.plain && p.field_uid.as_deref() == Some(uid)).map(|p| p.name.clone());
                    Some(((*key).to_string(), at))
                })
                .collect()
        })
        .collect();
    for (c, links) in columns.iter_mut().zip(found) {
        let Some(Value::Object(geo)) = &mut c.geo else { continue };
        for (key, at) in links {
            let Some(parent) = geo.remove(&key) else { continue };
            let level = if key == "country_field" { "country" } else { "state" };
            match at {
                Some(column) => {
                    geo.insert(level.into(), json!({ "column": column, "coding": parent["coding"] }));
                }
                None => {
                    let name = parent["name"].as_str().unwrap_or_default();
                    let mut w = Warning::new(
                        &format!("geo_{level}_not_projected"),
                        format!(
                            "{} is placed on a map by its {level}, {name}, which this query does not project: add {name} \
                             (hidden: true to carry it without showing it)",
                            c.name
                        ),
                    )
                    .projection(c.name.clone());
                    if let Some(uid) = &c.field_uid {
                        w = w.field(uid.clone());
                    }
                    warnings.push(w);
                }
            }
        }
    }
    warnings
}
