//! How a value is shown: a field's or a projection's `format` and
//! `display_type`. The engine carries both and applies neither. It checks
//! them where they are written, keeps them in one shape, and sends them
//! out with each result column. A client formats a value first and then
//! renders the formatted text by its display type.
//!
//! A template is text with `{{name}}` slots. Written on a field, the only
//! slot is `{{value}}`, the value being shown: the model does not know
//! which other columns a query will carry. Written on a projection, a slot
//! may also name another column of the same query, as the result names it.
//! See docs/presentation.md.

use serde_json::{Map, Value};

/// Where a format or display type is written, which decides what its
/// templates may read.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    /// On a field of the model: `{{value}}` only.
    Field,
    /// On a projection: `{{value}}` or one of the query's column names.
    Query(&'a [String]),
}

/// The slot every template may read: the value being shown.
pub const VALUE: &str = "value";

/// A format's types. `raw` says "no format", which on a projection clears
/// the field's.
pub const FORMAT_TYPES: &[&str] = &["raw", "number", "currency", "percent", "date", "datetime", "template"];

/// The display types the engine knows, and which data types each takes
/// (`None` for any). `none` clears a field's display type on a
/// projection. A type starting `x-` is the client's own and passes
/// through unchecked.
pub const DISPLAY_TYPES: &[(&str, Option<&[&str]>)] = &[
    ("none", None),
    ("link", None),
    ("email", Some(&["string"])),
    ("phone", None),
    ("image", Some(&["string"])),
    ("html", Some(&["string"])),
    ("markdown", Some(&["string"])),
    ("transcript", Some(&["string"])),
    ("json", Some(&["string"])),
];

/// The options each display type takes; each is a template.
fn display_options(kind: &str) -> &'static [&'static str] {
    match kind {
        "link" => &["href", "label"],
        "image" => &["alt"],
        _ => &[],
    }
}

/// The shortcut string a format may be written as: `currency:2`,
/// `number:0:abbreviate`, `percent:1`, `date:short`, `datetime:iso`,
/// `template:https://example.com/{{value}}`.
pub fn format_shortcut(syntax: &str) -> Result<Option<Value>, String> {
    let syntax = syntax.trim();
    if syntax.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = syntax.split(':').collect();
    let mut f = Map::new();
    let precision = |p: Option<&&str>| -> Result<Option<i64>, String> {
        match p.copied().filter(|s| !s.is_empty() && *s != "abbreviate") {
            None => Ok(None),
            Some(s) => precision_of(&Value::from(s)).map(Some),
        }
    };
    let kind = parts[0].trim().to_lowercase();
    match kind.as_str() {
        "raw" => {}
        "number" => {
            if let Some(p) = precision(parts.get(1))? {
                f.insert("precision".into(), Value::from(p));
            }
            if parts.contains(&"abbreviate") {
                f.insert("abbreviate".into(), Value::from(true));
            }
        }
        "currency" => {
            f.insert("precision".into(), Value::from(precision(parts.get(1))?.unwrap_or(2)));
            if let Some(unit) = parts.get(2).filter(|s| !s.is_empty() && **s != "abbreviate") {
                f.insert("unit".into(), Value::from(*unit));
            }
            if parts.contains(&"abbreviate") {
                f.insert("abbreviate".into(), Value::from(true));
            }
        }
        "percent" => {
            f.insert("precision".into(), Value::from(precision(parts.get(1))?.unwrap_or(2)));
        }
        "date" | "datetime" => {
            let style = parts[1..].join(":");
            let pattern = match (kind.as_str(), style.as_str()) {
                ("date", "short") => "%b %d, %Y",
                ("date", "long") => "%B %d, %Y",
                ("date", "iso" | "") => "%Y-%m-%d",
                (_, "short") => "%b %d, %Y %I:%M %p",
                (_, "long") => "%B %d, %Y at %I:%M:%S %p",
                (_, "iso" | "") => "%Y-%m-%d %H:%M:%S",
                (_, pattern) => pattern,
            };
            f.insert("pattern".into(), Value::from(pattern));
        }
        "template" => {
            f.insert("template".into(), Value::from(parts[1..].join(":")));
        }
        "html" | "javascript" => return Err(gone(&kind)),
        other => return Err(format!("format '{other}' is not a format; one of {}", FORMAT_TYPES.join(", "))),
    }
    f.insert("type".into(), Value::from(kind));
    Ok(Some(Value::Object(f)))
}

fn gone(kind: &str) -> String {
    match kind {
        "html" => "format type html is gone: write type: template with the markup, and display_type: html to render it".into(),
        _ => "format type javascript is not supported: a model does not carry code for its clients to run; use type: template".into(),
    }
}

/// A format as written, a shortcut string or a mapping, in its one shape:
/// `type` and the options that type takes, blanks dropped, precision an
/// integer, abbreviate kept only when true, template slots spelled as the
/// columns they read. `None` when nothing is said.
pub fn format(v: &Value, scope: Scope) -> Result<Option<Value>, String> {
    let m = match v {
        Value::Null => return Ok(None),
        Value::String(s) => match format_shortcut(s)? {
            Some(Value::Object(m)) => m,
            _ => return Ok(None),
        },
        Value::Object(m) => m.clone(),
        other => return Err(format!("a format is a shortcut string or a mapping, not {other}")),
    };
    let kind = match m.get("type") {
        Some(Value::String(t)) if !t.trim().is_empty() => t.trim().to_lowercase(),
        _ => return Err("a format needs a type".into()),
    };
    let allowed: &[&str] = match kind.as_str() {
        "raw" => &[],
        "number" => &["precision", "abbreviate", "delimiter", "separator", "units"],
        "currency" => &["precision", "abbreviate", "delimiter", "separator", "units", "unit"],
        "percent" => &["precision"],
        "date" | "datetime" => &["pattern"],
        "template" => &["template"],
        "html" | "javascript" => return Err(gone(&kind)),
        other => return Err(format!("format type '{other}' is not a format; one of {}", FORMAT_TYPES.join(", "))),
    };
    let mut out = Map::new();
    out.insert("type".into(), Value::from(kind.clone()));
    for (k, v) in m {
        if k == "type" || v.is_null() || matches!(&v, Value::String(s) if s.is_empty() && k != "template") {
            continue;
        }
        if !allowed.contains(&k.as_str()) {
            return Err(if allowed.is_empty() {
                format!("format {kind} takes no options, and '{k}' is one")
            } else {
                format!("format {kind} takes {}, not '{k}'", allowed.join(", "))
            });
        }
        let v = match k.as_str() {
            "precision" => Value::from(precision_of(&v)?),
            "abbreviate" => match truth(&v) {
                Some(true) => Value::from(true),
                Some(false) => continue,
                None => return Err(format!("format {kind}: abbreviate is true or false, not {v}")),
            },
            "units" => match &v {
                Value::Object(u) if u.values().all(Value::is_string) => v.clone(),
                _ => return Err(format!("format {kind}: units maps a unit name to its suffix, as thousand: K")),
            },
            "template" => match &v {
                Value::String(t) if !t.trim().is_empty() => Value::from(template(t, scope)?),
                _ => return Err("format template needs its template text".into()),
            },
            _ => match &v {
                Value::String(_) => v.clone(),
                _ => return Err(format!("format {kind}: {k} is text, not {v}")),
            },
        };
        out.insert(k, v);
    }
    if kind == "template" && !out.contains_key("template") {
        return Err("format template needs its template text".into());
    }
    Ok(Some(Value::Object(out)))
}

fn precision_of(v: &Value) -> Result<i64, String> {
    let n = match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    n.filter(|n| (0..=20).contains(n)).ok_or_else(|| format!("a format's precision is a whole number of digits from 0 to 20, not {v}"))
}

fn truth(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A display type as written, a name or a mapping with a `type`, in its
/// one shape: a mapping. `data_type` is the column's, for the types that
/// render text only. `url` and `phone_number`, strata's names, read as
/// `link` and `phone`. `default` says nothing, so a projection that
/// writes it keeps the field's display type. `None` when nothing is said.
pub fn display(v: &Value, data_type: Option<&str>, scope: Scope) -> Result<Option<Value>, String> {
    let m = match v {
        Value::Null => return Ok(None),
        Value::String(s) => {
            let mut m = Map::new();
            m.insert("type".into(), Value::from(s.clone()));
            m
        }
        Value::Object(m) => m.clone(),
        other => return Err(format!("a display_type is a name or a mapping with a type, not {other}")),
    };
    let kind = match m.get("type") {
        Some(Value::String(t)) if !t.trim().is_empty() => t.trim().to_lowercase(),
        _ => return Err("a display_type needs a type".into()),
    };
    let kind = match kind.as_str() {
        "url" => "link".to_string(),
        "phone_number" => "phone".to_string(),
        "default" => return Ok(None),
        _ => kind,
    };
    if kind.starts_with("x-") {
        let mut out = m;
        out.insert("type".into(), Value::from(kind));
        return Ok(Some(Value::Object(out)));
    }
    let Some((_, takes)) = DISPLAY_TYPES.iter().find(|(k, _)| *k == kind) else {
        let known: Vec<&str> = DISPLAY_TYPES.iter().map(|(k, _)| *k).collect();
        return Err(format!(
            "display_type '{kind}' is not one this engine knows ({}); a client's own type starts with x-",
            known.join(", ")
        ));
    };
    if let (Some(takes), Some(dt)) = (takes, data_type) {
        if !takes.contains(&dt) {
            return Err(format!("display_type {kind} renders text, and this column is {dt}"));
        }
    }
    let allowed = display_options(&kind);
    let mut out = Map::new();
    out.insert("type".into(), Value::from(kind.clone()));
    for (k, v) in m {
        if k == "type" || v.is_null() {
            continue;
        }
        if !allowed.contains(&k.as_str()) {
            return Err(if allowed.is_empty() {
                format!("display_type {kind} takes no options, and '{k}' is one")
            } else {
                format!("display_type {kind} takes {}, not '{k}'", allowed.join(", "))
            });
        }
        let Value::String(t) = &v else { return Err(format!("display_type {kind}: {k} is a template, not {v}")) };
        out.insert(k, Value::from(template(t, scope)?));
    }
    Ok(Some(Value::Object(out)))
}

/// The places a `geo` may say a value is, and the other names each is
/// written as. See docs/presentation.md, "Geo".
pub const GEO_LEVELS: &[&str] = &["continent", "country", "state", "county", "city", "postal_code", "latitude", "longitude", "point"];

/// The keys that name another dimension for a place's parent, and the
/// levels each goes on: a state's country, a city's state.
pub const GEO_PARENTS: &[(&str, &str, &[&str])] = &[
    ("country_field", "country", &["state", "county", "city", "postal_code"]),
    ("state_field", "state", &["county", "city", "postal_code"]),
];

/// A level as written, in its one name: `province` is a state and `zip`
/// a postal code.
fn geo_level(v: Option<&Value>) -> Result<&'static str, String> {
    let Some(Value::String(l)) = v else { return Err("a geo mapping needs a level".into()) };
    let l = l.trim().to_lowercase();
    let l = match l.as_str() {
        "province" => "state",
        "zip" | "zip_code" => "postal_code",
        other => other,
    };
    GEO_LEVELS
        .iter()
        .find(|k| **k == l)
        .copied()
        .ok_or_else(|| format!("geo level '{l}' is not one of {} (or province, zip)", GEO_LEVELS.join(", ")))
}

/// How a level's places may be spelled, the first being the default.
/// Empty for a level that takes no coding.
fn geo_codings(level: &str) -> &'static [&'static str] {
    match level {
        "country" => &["name", "iso2", "iso3"],
        "state" => &["name", "code", "iso", "fips"],
        // A county by its name, or by its US FIPS code: five digits, the
        // state's two and the county's three (48201 is Harris, TX).
        "county" => &["name", "fips"],
        // A point is one value holding both coordinates: `38.9,-77.0`
        // latitude first, `POINT(-77.0 38.9)` longitude first, or GeoJSON.
        "point" => &["latlng", "wkt", "geojson"],
        _ => &[],
    }
}

/// The level, coding and country of one mapping, checked, in the order
/// they are sent.
fn geo_head(m: &Map<String, Value>, what: &str) -> Result<Map<String, Value>, String> {
    let level = geo_level(m.get("level")).map_err(|e| format!("{what}: {e}"))?;
    let mut out = Map::new();
    out.insert("level".into(), Value::from(level));
    let codings = geo_codings(level);
    match m.get("coding") {
        None | Some(Value::Null) => {
            if let Some(default) = codings.first() {
                out.insert("coding".into(), Value::from(*default));
            }
        }
        Some(Value::String(c)) => {
            let c = c.trim().to_lowercase();
            if codings.is_empty() {
                return Err(format!("{what}: geo level {level} takes no coding"));
            }
            if !codings.contains(&c.as_str()) {
                return Err(format!("{what}: geo level {level} is coded as {}, not '{c}'", codings.join(", ")));
            }
            out.insert("coding".into(), Value::from(c));
        }
        Some(other) => return Err(format!("{what}: a geo coding is a name, not {other}")),
    }
    // A FIPS code is the United States' own: the country is US, said or not.
    if out.get("coding").is_some_and(|c| c == "fips") {
        if m.get("country_field").is_some_and(|c| !c.is_null()) {
            return Err(format!("{what}: FIPS codes are US only, so a {level} coded fips takes no country_field"));
        }
        match m.get("country") {
            None | Some(Value::Null) => {
                out.insert("country".into(), Value::from("US"));
                return Ok(out);
            }
            Some(Value::String(c)) if c.trim().eq_ignore_ascii_case("US") => {}
            Some(other) => return Err(format!("{what}: FIPS codes are US only, so a {level} coded fips is in US, not {other}")),
        }
    }
    match m.get("country") {
        None | Some(Value::Null) => {
            if level == "state" && out["coding"] == "code" && !m.contains_key("country_field") {
                return Err(format!(
                    "{what}: state codes need their country (country: US, or country_field: a dimension), or coding: iso (US-MD)"
                ));
            }
        }
        Some(Value::String(c)) => {
            if !matches!(level, "state" | "county" | "city" | "postal_code") {
                return Err(format!("{what}: country goes on a state, county, city or postal_code level, not {level}"));
            }
            let c = c.trim().to_uppercase();
            if c.len() != 2 || !c.chars().all(|ch| ch.is_ascii_alphabetic()) {
                return Err(format!("{what}: country is a two-letter ISO code (US, CA), not '{c}'"));
            }
            out.insert("country".into(), Value::from(c));
        }
        Some(other) => return Err(format!("{what}: country is a two-letter ISO code, not {other}")),
    }
    Ok(out)
}

/// A place as written in a list of members: text, or a number for a
/// postal code.
fn geo_place(v: &Value, what: &str) -> Result<Value, String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Ok(Value::from(s.trim())),
        Value::Number(n) => Ok(Value::from(n.to_string())),
        other => Err(format!("{what}: a member is a place's name or code, not {other}")),
    }
}

/// A group's places in its coding: a FIPS code padded to its width, so a
/// number that lost its leading zero (6037) is the county it named
/// ("06037"), and refused when it is no such code.
fn geo_places(list: &[Value], group: &Map<String, Value>, what: &str) -> Result<Vec<Value>, String> {
    let width = match (group["level"].as_str(), group.get("coding").and_then(Value::as_str)) {
        (Some("state"), Some("fips")) => 2,
        (Some("county"), Some("fips")) => 5,
        _ => return list.iter().map(|p| geo_place(p, what)).collect(),
    };
    let wrong = |p: &Value| format!("{what}: a FIPS code here is {width} digits, not {p}");
    list.iter()
        .map(|p| match p {
            Value::Number(n) => match n.as_u64() {
                Some(n) if n.to_string().len() <= width => Ok(Value::from(format!("{n:0width$}"))),
                _ => Err(wrong(p)),
            },
            Value::String(t) if t.trim().len() == width && t.trim().chars().all(|c| c.is_ascii_digit()) => Ok(Value::from(t.trim())),
            _ => Err(wrong(p)),
        })
        .collect()
}

/// The text of a warning that county names may not say their state.
const COUNTY_WITHOUT_STATE: &str = "geo_county_without_state";

/// A field's `geo` as written, a level's name or a mapping, in its one
/// shape: a mapping with the level's name, its coding filled in, and
/// with `members` every value's places as a complete mapping of their
/// own. `data_type` is the field's. The second part of the answer is the
/// warnings: a place under two values. `None` when nothing is said.
pub fn geo(v: &Value, data_type: Option<&str>) -> Result<(Option<Value>, Vec<String>), String> {
    let m = match v {
        Value::Null => return Ok((None, vec![])),
        Value::String(s) => {
            let mut m = Map::new();
            m.insert("level".into(), Value::from(s.clone()));
            m
        }
        Value::Object(m) => m.clone(),
        other => return Err(format!("a geo is a level's name or a mapping with a level, not {other}")),
    };
    for k in m.keys() {
        if !matches!(k.as_str(), "level" | "coding" | "country" | "members" | "country_field" | "state_field") {
            return Err(format!("geo takes level, coding, country, country_field, state_field and members, not '{k}'"));
        }
    }
    let mut out = geo_head(&m, "geo")?;
    let level = out["level"].as_str().unwrap_or_default().to_string();
    if matches!(level.as_str(), "latitude" | "longitude") && !matches!(data_type, None | Some("decimal" | "integer" | "bigint")) {
        return Err(format!("geo {level} is a number, and this field is {}", data_type.unwrap_or_default()));
    }
    if level == "point" && matches!(data_type, Some("decimal" | "integer" | "bigint")) {
        return Err(format!(
            "geo point is one value holding both coordinates, and this field is {}: use latitude and longitude",
            data_type.unwrap_or_default()
        ));
    }
    // A parent named by a dimension: the name as written, which the
    // loader resolves once every field is known.
    for (key, _, levels) in GEO_PARENTS {
        match m.get(*key) {
            None | Some(Value::Null) => {}
            Some(Value::String(name)) if !name.trim().is_empty() => {
                if !levels.contains(&level.as_str()) {
                    return Err(format!("geo {key} goes on a {} level, not {level}", levels.join(", ")));
                }
                if *key == "country_field" && m.get("country").is_some_and(|c| !c.is_null()) {
                    return Err("geo takes country or country_field, not both".into());
                }
                if m.get("members").is_some_and(|v| !v.is_null()) {
                    return Err(format!("geo {key} is for a field whose values are places, not one with members"));
                }
                out.insert((*key).into(), Value::from(name.trim()));
            }
            Some(other) => return Err(format!("geo {key} is a dimension's name, not {other}")),
        }
    }
    let mut warnings = Vec::new();
    match m.get("members") {
        None | Some(Value::Null) => {}
        Some(_) if matches!(level.as_str(), "latitude" | "longitude" | "point") => return Err(format!("geo {level} takes no members")),
        Some(Value::Object(values)) => {
            let mut groups = Map::new();
            // Each place, as its level, coding, country and spelling, and
            // the first value it was listed under.
            let mut seen: Vec<(String, String)> = Vec::new();
            for (value, places) in values {
                let what = format!("geo member '{value}'");
                let group = match places {
                    Value::Array(list) => {
                        let mut g = out.clone();
                        g.insert("members".into(), Value::Array(geo_places(list, &g, &what)?));
                        g
                    }
                    Value::Object(inner) => {
                        for k in inner.keys() {
                            if !matches!(k.as_str(), "level" | "coding" | "country" | "members") {
                                return Err(format!("{what} takes level, coding, country and members, not '{k}'"));
                            }
                        }
                        let mut g = geo_head(inner, &what)?;
                        if matches!(g["level"].as_str(), Some("latitude" | "longitude" | "point")) {
                            return Err(format!("{what}: a group's places are not latitudes, longitudes or points"));
                        }
                        let Some(Value::Array(list)) = inner.get("members") else {
                            return Err(format!("{what}: members is a list of places"));
                        };
                        g.insert("members".into(), Value::Array(geo_places(list, &g, &what)?));
                        g
                    }
                    other => return Err(format!("{what} is a list of places or a mapping with a level, not {other}")),
                };
                // A county's name repeats across states: one listed
                // without its state may be any of them.
                if group["level"] == "county" && group.get("coding").is_some_and(|c| c == "name") {
                    let bare: Vec<&str> =
                        group["members"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|p| !p.contains(',')).collect();
                    if !bare.is_empty() {
                        warnings.push(format!(
                            "{COUNTY_WITHOUT_STATE}: geo member '{value}' names counties without their state ({}), and county names repeat across states (Douglas is in twelve): write each with its state (\"Harris County, TX\") or use coding: fips",
                            bare.join(", ")
                        ));
                    }
                }
                let head = format!(
                    "{}|{}|{}",
                    group["level"],
                    group.get("coding").unwrap_or(&Value::Null),
                    group.get("country").unwrap_or(&Value::Null)
                );
                for place in group["members"].as_array().into_iter().flatten() {
                    let key = format!("{head}|{}", place.as_str().unwrap_or_default().to_lowercase());
                    match seen.iter().find(|(k, _)| *k == key) {
                        Some((_, first)) if first != value => warnings
                            .push(format!("geo: {} is a member of both '{first}' and '{value}'", place.as_str().unwrap_or_default())),
                        Some(_) => {}
                        None => seen.push((key, value.clone())),
                    }
                }
                groups.insert(value.clone(), Value::Object(group));
            }
            out.insert("members".into(), Value::Object(groups));
        }
        Some(other) => return Err(format!("geo members maps each value of the field to its places, not {other}")),
    }
    if level == "county" && out["coding"] == "name" && !out.contains_key("members") && !out.contains_key("state_field") {
        warnings.push(format!(
            "{COUNTY_WITHOUT_STATE}: county names repeat across states (Douglas is in twelve): give state_field, or values that carry their state (\"Harris County, TX\")"
        ));
    }
    Ok((Some(Value::Object(out)), warnings))
}

/// The names a template's slots read, as written and in order.
pub fn slots(t: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut rest = t;
    while let Some(at) = rest.find("{{") {
        let after = &rest[at + 2..];
        let Some(end) = after.find("}}") else { return Err(format!("template '{t}' opens a slot with {{{{ and never closes it")) };
        let name = after[..end].trim();
        if name.is_empty() {
            return Err(format!("template '{t}' has an empty slot; write {{{{value}}}}"));
        }
        names.push(name.to_string());
        rest = &after[end + 2..];
    }
    Ok(names)
}

/// A template checked against what its scope lets it read, with every
/// slot spelled `{{name}}` as the column it reads is named, so a client
/// looks the name up in the row as it is.
fn template(t: &str, scope: Scope) -> Result<String, String> {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    slots(t)?;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after.find("}}").expect("checked by slots");
        let name = after[..end].trim();
        let spelled = if name.eq_ignore_ascii_case(VALUE) {
            VALUE.to_string()
        } else {
            match scope {
                Scope::Field => {
                    return Err(format!(
                        "template '{t}' reads {{{{{name}}}}}; a field's template reads only {{{{value}}}}, and a query's projection may read its other columns"
                    ))
                }
                Scope::Query(columns) => match columns.iter().find(|c| c.trim().eq_ignore_ascii_case(name)) {
                    Some(c) => c.clone(),
                    None => {
                        return Err(format!(
                            "template '{t}' reads {{{{{name}}}}}, which is not a column of this query; it has {}",
                            columns.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ")
                        ))
                    }
                },
            }
        };
        out.push_str("{{");
        out.push_str(&spelled);
        out.push_str("}}");
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The slots a format or display type reads, besides `{{value}}`: the
/// columns a result must carry for it to render.
pub fn reads(v: &Value) -> Vec<String> {
    let mut names = Vec::new();
    if let Value::Object(m) = v {
        let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.starts_with("x-") {
            return names;
        }
        for (k, t) in m {
            if k == "type" {
                continue;
            }
            if let Value::String(t) = t {
                for n in slots(t).unwrap_or_default() {
                    if !n.eq_ignore_ascii_case(VALUE) && !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shortcuts_read_as_before() {
        assert_eq!(format_shortcut("currency:2").unwrap(), Some(json!({"type": "currency", "precision": 2})));
        assert_eq!(format_shortcut("number:2:abbreviate").unwrap(), Some(json!({"type": "number", "precision": 2, "abbreviate": true})));
        assert_eq!(format_shortcut("date:short").unwrap(), Some(json!({"type": "date", "pattern": "%b %d, %Y"})));
        assert_eq!(format_shortcut("datetime:%H:%M").unwrap(), Some(json!({"type": "datetime", "pattern": "%H:%M"})));
        assert_eq!(format_shortcut("raw").unwrap(), Some(json!({"type": "raw"})));
        assert_eq!(
            format_shortcut("template:https://x.io/{{value}}").unwrap(),
            Some(json!({"type": "template", "template": "https://x.io/{{value}}"}))
        );
        assert!(format_shortcut("nope").unwrap_err().contains("not a format"));
        assert!(format_shortcut("html:<b>{{value}}</b>").unwrap_err().contains("display_type: html"));
        assert!(format_shortcut("javascript:x => x").unwrap_err().contains("not supported"));
        assert!(format_shortcut("number:many").unwrap_err().contains("precision"));
    }

    #[test]
    fn a_mapping_is_checked_and_kept_in_one_shape() {
        let f = format(&json!({"type": "Number", "precision": "2", "abbreviate": "yes", "delimiter": ""}), Scope::Field).unwrap();
        assert_eq!(f, Some(json!({"type": "number", "precision": 2, "abbreviate": true})));
        assert_eq!(
            format(&json!({"type": "percent", "abbreviate": false}), Scope::Field).unwrap_err(),
            "format percent takes precision, not 'abbreviate'"
        );
        assert!(format(&json!({"precision": 2}), Scope::Field).unwrap_err().contains("needs a type"));
        assert!(format(&json!({"type": "number", "precision": 30}), Scope::Field).is_err());
        assert!(format(&json!({"type": "template"}), Scope::Field).unwrap_err().contains("template text"));
        assert_eq!(format(&Value::Null, Scope::Field).unwrap(), None);
    }

    #[test]
    fn a_fields_template_reads_only_its_value() {
        let ok = format(&json!({"type": "template", "template": "https://crm/{{ Value }}"}), Scope::Field).unwrap();
        assert_eq!(ok.unwrap()["template"], "https://crm/{{value}}");
        let e = format(&json!({"type": "template", "template": "{{Account Id}}"}), Scope::Field).unwrap_err();
        assert!(e.contains("reads only {{value}}"), "{e}");
        assert!(slots("a {{value").unwrap_err().contains("never closes"));
        assert!(slots("a {{ }}").unwrap_err().contains("empty slot"));
    }

    #[test]
    fn a_projections_template_reads_the_querys_columns() {
        let cols = vec!["Account Name".to_string(), "Account Id".to_string()];
        let d = display(
            &json!({"type": "link", "href": "https://crm/{{account id}}", "label": "{{value}}"}),
            Some("string"),
            Scope::Query(&cols),
        )
        .unwrap()
        .unwrap();
        assert_eq!(d, json!({"type": "link", "href": "https://crm/{{Account Id}}", "label": "{{value}}"}));
        assert_eq!(reads(&d), vec!["Account Id".to_string()]);
        let e = display(&json!({"type": "link", "href": "{{Region}}"}), None, Scope::Query(&cols)).unwrap_err();
        assert!(e.contains("not a column of this query") && e.contains("'Account Id'"), "{e}");
    }

    #[test]
    fn display_types() {
        assert_eq!(display(&json!("url"), Some("integer"), Scope::Field).unwrap(), Some(json!({"type": "link"})));
        assert_eq!(display(&json!("phone_number"), None, Scope::Field).unwrap(), Some(json!({"type": "phone"})));
        assert_eq!(display(&json!("default"), None, Scope::Field).unwrap(), None);
        assert_eq!(display(&json!("none"), None, Scope::Field).unwrap(), Some(json!({"type": "none"})));
        assert!(display(&json!("transcript"), Some("integer"), Scope::Field).unwrap_err().contains("renders text"));
        assert!(display(&json!("sparkle"), None, Scope::Field).unwrap_err().contains("x-"));
        assert!(display(&json!({"type": "email", "href": "x"}), None, Scope::Field).unwrap_err().contains("no options"));
        let own = json!({"type": "x-chart", "anything": {"goes": 1}});
        assert_eq!(display(&own, Some("integer"), Scope::Field).unwrap(), Some(own));
    }

    #[test]
    fn a_geo_name_is_a_level_with_its_default_coding() {
        let g = |v: Value| geo(&v, Some("string")).unwrap().0;
        assert_eq!(g(json!("country")), Some(json!({"level": "country", "coding": "name"})));
        assert_eq!(g(json!("Province")), Some(json!({"level": "state", "coding": "name"})));
        assert_eq!(g(json!("zip")), Some(json!({"level": "postal_code"})));
        assert_eq!(g(json!({"level": "zip", "country": "de"})), Some(json!({"level": "postal_code", "country": "DE"})));
        assert_eq!(
            g(json!({"level": "state", "coding": "code", "country": "us"})),
            Some(json!({"level": "state", "coding": "code", "country": "US"}))
        );
        assert_eq!(geo(&Value::Null, None).unwrap().0, None);
    }

    #[test]
    fn a_geo_is_checked_where_it_is_written() {
        let e = |v: Value| geo(&v, Some("string")).unwrap_err();
        assert!(e(json!("planet")).contains("is not one of"));
        assert!(e(json!({"coding": "iso2"})).contains("needs a level"));
        assert!(e(json!({"level": "city", "coding": "name"})).contains("takes no coding"));
        assert_eq!(geo(&json!({"level": "city", "country": "us"}), None).unwrap().0, Some(json!({"level": "city", "country": "US"})));
        assert!(e(json!({"level": "country", "coding": "code"})).contains("iso2"));
        assert!(e(json!({"level": "state", "coding": "code"})).contains("need their country"));
        assert!(e(json!({"level": "country", "country": "US"})).contains("state, county, city or postal_code"));
        assert!(e(json!({"level": "state", "country": "USA"})).contains("two-letter"));
        assert!(e(json!({"level": "state", "shape": "x"})).contains("not 'shape'"));
        assert!(e(json!({"level": "state", "members": ["MD"]})).contains("maps each value"));
        assert!(e(json!({"level": "state", "members": {"West": {"members": ["CA"]}}})).contains("needs a level"));
        assert!(e(json!({"level": "state", "members": {"West": {"level": "state", "members": {"x": ["CA"]}}}})).contains("list of places"));
        assert!(geo(&json!("latitude"), Some("string")).unwrap_err().contains("is a number"));
        assert!(geo(&json!({"level": "longitude", "members": {"a": [1]}}), Some("decimal")).unwrap_err().contains("no members"));
        assert_eq!(geo(&json!("latitude"), Some("decimal")).unwrap().0, Some(json!({"level": "latitude"})));
    }

    #[test]
    fn a_geo_with_members_says_which_places_each_value_stands_for() {
        let (g, warnings) = geo(
            &json!({"level": "state", "coding": "code", "country": "US", "members": {
                "Northeast": ["MD", "VA", "NY"],
                "EMEA": {"level": "country", "coding": "iso2", "members": ["GB", "FR"]},
                "Zips": {"level": "zip", "country": "US", "members": [10115]}
            }}),
            Some("string"),
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            g.unwrap(),
            json!({"level": "state", "coding": "code", "country": "US", "members": {
                "Northeast": {"level": "state", "coding": "code", "country": "US", "members": ["MD", "VA", "NY"]},
                "EMEA": {"level": "country", "coding": "iso2", "members": ["GB", "FR"]},
                "Zips": {"level": "postal_code", "country": "US", "members": ["10115"]}
            }})
        );
    }

    #[test]
    fn a_place_under_two_values_is_a_warning() {
        let (g, warnings) =
            geo(&json!({"level": "state", "members": {"East": ["Maryland", "Virginia"], "South": ["virginia"]}}), None).unwrap();
        assert!(g.is_some());
        assert_eq!(warnings, vec!["geo: virginia is a member of both 'East' and 'South'".to_string()]);
        // The same spelling at another level is another place.
        let (_, warnings) = geo(
            &json!({"level": "state", "coding": "iso", "members": {"A": ["GA"], "B": {"level": "country", "coding": "iso2", "members": ["GA"]}}}),
            None,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    #[test]
    fn a_county_is_a_place_below_a_state() {
        let g = |v: Value, t: &str| geo(&v, Some(t)).unwrap();
        // By name, with its state beside it: nothing to warn of.
        let (named, warnings) = g(json!({"level": "county", "country": "us", "state_field": "State"}), "string");
        assert_eq!(named, Some(json!({"level": "county", "coding": "name", "country": "US", "state_field": "State"})));
        assert!(warnings.is_empty(), "{warnings:?}");
        // By FIPS code: US, said or not, and a number is a fine column.
        assert_eq!(
            g(json!({"level": "county", "coding": "fips"}), "integer").0,
            Some(json!({"level": "county", "coding": "fips", "country": "US"}))
        );
        assert_eq!(
            g(json!({"level": "county", "coding": "FIPS", "country": "US"}), "string").0,
            Some(json!({"level": "county", "coding": "fips", "country": "US"}))
        );
        assert_eq!(
            g(json!({"level": "state", "coding": "fips"}), "string").0,
            Some(json!({"level": "state", "coding": "fips", "country": "US"}))
        );
        // A county's country may come from a dimension too.
        let (by_field, _) = g(json!({"level": "county", "country_field": "Country", "state_field": "State"}), "string");
        assert_eq!(by_field.unwrap()["country_field"], "Country");
    }

    #[test]
    fn fips_is_the_united_states_own() {
        let e = |v: Value| geo(&v, Some("string")).unwrap_err();
        assert!(e(json!({"level": "county", "coding": "fips", "country": "CA"})).contains("US only"));
        assert!(e(json!({"level": "state", "coding": "fips", "country": "MX"})).contains("US only"));
        assert!(e(json!({"level": "county", "coding": "fips", "country_field": "Country"})).contains("no country_field"));
        assert!(e(json!({"level": "county", "coding": "iso"})).contains("name, fips"));
        assert!(e(json!({"level": "city", "coding": "fips"})).contains("takes no coding"));
    }

    #[test]
    fn a_county_name_without_its_state_is_a_warning_with_a_code() {
        let (_, warnings) = geo(&json!("county"), Some("string")).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("geo_county_without_state: ") && warnings[0].contains("state_field"), "{warnings:?}");
        // Coded by FIPS, a county is exact alone.
        assert!(geo(&json!({"level": "county", "coding": "fips"}), None).unwrap().1.is_empty());
        // In members, only the names that leave their state out, named.
        let (_, warnings) = geo(
            &json!({"level": "county", "country": "US", "members": {
                "Gulf Coast": ["Harris County, TX", "Galveston"],
                "Denver Metro": ["Denver County, CO", "Douglas County, CO"]
            }}),
            Some("string"),
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("geo_county_without_state: geo member 'Gulf Coast'"), "{warnings:?}");
        assert!(
            warnings[0].contains("(Galveston)") && warnings[0].contains("coding: fips") && !warnings[0].contains("state_field"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_fips_member_is_padded_to_its_width() {
        let (g, warnings) = geo(
            &json!({"level": "county", "coding": "fips", "members": {
                "West": [6037, "06059", "48201"],
                "States": {"level": "state", "coding": "fips", "members": [6, "48"]}
            }}),
            Some("string"),
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let g = g.unwrap();
        assert_eq!(
            g["members"]["West"],
            json!({"level": "county", "coding": "fips", "country": "US", "members": ["06037", "06059", "48201"]})
        );
        assert_eq!(g["members"]["States"]["members"], json!(["06", "48"]));
        let e = |members: Value| geo(&json!({"level": "county", "coding": "fips", "members": {"A": members}}), None).unwrap_err();
        assert!(e(json!(["6037"])).contains("5 digits"), "text is written whole");
        assert!(e(json!([480201])).contains("5 digits"));
        assert!(e(json!(["Harris"])).contains("5 digits"));
        assert!(e(json!([-1])).contains("5 digits"));
    }
}
