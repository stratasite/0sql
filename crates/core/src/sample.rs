//! A dimension's sample: the statement that reads its values, and the
//! values as a server holds them once read.
//!
//! Each dimension resolves to one statement, and this is the one place
//! that builds it. Without a `sample_sql` the planner is asked, as for
//! any query, for the dimension with a count beside it, most frequent
//! first; the count is what makes the statement a `GROUP BY`, so each
//! value comes back once. With a `sample_sql` the planner is not asked:
//! the modeller's statement is the statement.
//!
//! Either way the statement is limited to two rows more than the
//! sample's size ([`rows_read`]): one that tells a list that was cut
//! from one that is whole, and one for the null group, which is a row
//! and not a value. A `sample_sql` is given that limit in its dialect,
//! in place of any it wrote for itself (`zsql_dialect`'s
//! `limit_statement`).
//!
//! A sample is found by its statement (the key of the result cache), so
//! the same dimension at two sizes is two samples, and two branches
//! that plan the same text share one. See `docs/sampling.md`.
//!
//! [`LoadedSample`] is a sample ready to serve: its rows as the text a page
//! is cut from, each value folded once for a search, and what the rows
//! say about the column.

use crate::error::{Error, Result};
use crate::model::Model;
use crate::request::{unlimited, SqlRequest};
use serde_json::Value;
use std::sync::Arc;
use zsql_semantic::{Field, FieldKind, SampleExpiry};

/// The statement a dimension's sample is read by.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleStatement {
    pub field_uid: String,
    pub field_name: String,
    /// Where it runs: the datasource the planner chose, or for a
    /// `sample_sql` the one the field's first table is on.
    pub datasource_uid: String,
    pub sql: String,
    /// The modeller's own statement, limited to the sample's size.
    pub own_sql: bool,
    /// How many values the sample keeps.
    pub sample_size: i64,
    /// The field's own `sample_size`, when it was above the server's
    /// most and `sample_size` is that most instead.
    pub capped_from: Option<i64>,
    /// What its result is found by, worked out once by whoever keeps
    /// results: a model is one project's, so the statement has one.
    key: std::sync::OnceLock<String>,
}

impl SampleStatement {
    /// The key its result is found by: `make`s it the first time.
    pub fn key(&self, make: impl FnOnce() -> String) -> &str {
        self.key.get_or_init(make)
    }

    /// How its rows are read into a sample.
    pub fn shape(&self) -> Shape {
        let size = self.sample_size.max(1) as usize;
        if self.own_sql {
            Shape::Own { size }
        } else {
            Shape::Planned { size }
        }
    }

    /// The most rows the statement returns, and the most that are read
    /// of it.
    pub fn rows_read(&self) -> u64 {
        rows_read(self.sample_size.max(1) as usize) as u64
    }
}

/// The rows a sample of `size` values is read from, at most: its
/// values, one more that says the list was cut, and the null group.
pub fn rows_read(size: usize) -> usize {
    size + 2
}

/// Why a dimension is not sampled, in the words a caller is given.
fn not_sampled(why: String) -> Error {
    Error::new(crate::error::Kind::NotFound, "NotSampled", why)
}

impl Model {
    /// A dimension by uid or by name, else by a unique substring of a
    /// dimension's uid, name or synonyms (hidden ones included).
    /// Several substring matches are an `Ambiguous` refusal naming
    /// them; a near miss is never taken for the caller.
    pub fn dimension(&self, dim: &str) -> Result<&Field> {
        let u = self.semantic();
        if let Some(f) = u.field_by_uid(dim, Some(FieldKind::Dimension)).or_else(|| u.field_by_name(dim, FieldKind::Dimension)) {
            return Ok(f);
        }
        let needle = dim.trim().to_lowercase();
        let contains = |s: &str| !needle.is_empty() && s.to_lowercase().contains(&needle);
        let hits: Vec<&Field> = u
            .fields()
            .iter()
            .filter(|f| f.is_dimension() && (contains(&f.uid) || contains(&f.name) || f.synonyms.iter().any(|s| contains(s))))
            .collect();
        match hits.as_slice() {
            [one] => Ok(one),
            [] => Err(Error::not_found(format!("no dimension matches '{dim}'"))),
            many => {
                let uids: Vec<&str> = many.iter().map(|f| f.uid.as_str()).collect();
                Err(Error::invalid("Ambiguous", format!("'{dim}' matches several dimensions: {}", uids.join(", "))))
            }
        }
    }

    /// A dimension by uid or exact name and nothing looser: what a
    /// request that names several is held to.
    pub fn dimension_exactly(&self, dim: &str) -> Result<&Field> {
        let u = self.semantic();
        u.field_by_uid(dim, Some(FieldKind::Dimension))
            .or_else(|| u.field_by_name(dim, FieldKind::Dimension))
            .ok_or_else(|| Error::invalid("Invalid", format!("no dimension is called '{dim}': name each by its uid or its exact name")))
    }

    /// Whether the model lets this dimension be sampled, and why not
    /// when it does not. `own_sql` says whether a modeller's
    /// `sample_sql` is run here at all.
    pub fn sampling_of(&self, field: &Field, own_sql: bool) -> Result<()> {
        if !field.enable_sampling {
            return Err(not_sampled(format!("sampling is not enabled for {}: set enable_sampling: true in the model", field.name)));
        }
        if field.sample_sql.is_some() && !own_sql {
            return Err(not_sampled(format!(
                "{} is sampled by a sample_sql, and this server does not run one (ZSQL_SAMPLE_SQL is off)",
                field.name
            )));
        }
        Ok(())
    }

    /// The statement that samples `field`, at `size` values or at the
    /// field's own, under `most`, the server's ceiling. A `size` asked
    /// for above it is refused; a field's own above it is lowered to it,
    /// and the statement says so in `capped_from`. Planned once for each
    /// size and remembered for as long as the model is loaded.
    pub fn sample_statement(&self, field: &Field, size: Option<i64>, most: i64) -> Result<Arc<SampleStatement>> {
        let (size, capped_from) = match size {
            Some(size) if !(1..=most).contains(&size) => {
                return Err(Error::invalid(
                    "Invalid",
                    format!("sample_size {size} is not between 1 and {most}, this server's most (ZSQL_SAMPLE_SIZE_MAX)"),
                ));
            }
            Some(size) => (size, None),
            None if field.sample_size > most => (most, Some(field.sample_size)),
            None => (field.sample_size.max(1), None),
        };
        let key = (field.id, size, capped_from);
        if let Some(found) = self.sample_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key) {
            return Ok(found.clone());
        }
        let made = Arc::new(SampleStatement { capped_from, ..self.sample_statement_of(field, size)? });
        self.sample_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, made.clone());
        Ok(made)
    }

    fn sample_statement_of(&self, field: &Field, size: i64) -> Result<SampleStatement> {
        let s = self.semantic().snapshot();
        // The modeller's own statement, on the datasource the field's
        // first table is on, under the sample's limit in place of its
        // own.
        if let Some(own) = &field.sample_sql {
            let datasource = s
                .expressions
                .iter()
                .filter(|e| e.field_id == field.id)
                .filter_map(|e| s.tables.iter().find(|t| t.id == e.table_id))
                .filter_map(|t| s.datasources.iter().find(|d| d.id == t.datasource_id))
                .next()
                .ok_or_else(|| {
                    Error::unprocessable("Invalid", format!("{} is on no table, so its sample_sql has nowhere to run", field.name))
                })?;
            let dialect = self.dialects.get(&datasource.adapter)?;
            let (sql, _) = dialect.limit_statement(own, rows_read(size as usize) as u64)?;
            return Ok(SampleStatement {
                field_uid: field.uid.clone(),
                field_name: field.name.clone(),
                datasource_uid: datasource.uid.clone(),
                sql,
                own_sql: true,
                sample_size: size,
                capped_from: None,
                key: std::sync::OnceLock::new(),
            });
        }
        // Through the planner, like any other query: the dimension, a
        // count as a calculation, descending, two rows more than the
        // size, and the field's own tables as hints: its lookup tables
        // when it has any, else every table it is on. The count names
        // no field, so without hints a dimension that several facts
        // reach is refused as ambiguous. The dimension is projected
        // quoted, so a name that holds a keyword or a comma reads as
        // the one field it is.
        let own_tables = |lookup_only: bool| -> Vec<String> {
            let mut uids: Vec<String> = Vec::new();
            for e in s.expressions.iter().filter(|e| e.field_id == field.id && (e.lookup || !lookup_only)) {
                if let Some(t) = s.tables.iter().find(|t| t.id == e.table_id) {
                    if !uids.contains(&t.uid) {
                        uids.push(t.uid.clone());
                    }
                }
            }
            uids
        };
        let lookups = own_tables(true);
        let tables = if lookups.is_empty() { own_tables(false) } else { lookups };
        let dim = format!("\"{}\"", field.name.replace('"', "\"\""));
        let hints = if tables.is_empty() { String::new() } else { format!(", hints ({})", tables.join(", ")) };
        let line = format!("{dim}, calc(count(*), integer) as n desc, limit {}{hints}", rows_read(size as usize));
        // A policy needs a context to plan under; a sample is read
        // under an empty one.
        let context = (!s.security_policies.is_empty()).then(zsql_spec::SecurityContext::default);
        let planned = self.plan_request(SqlRequest { spec: None, expr: Some(line), context }, false, &unlimited)?;
        let dialect = self.dialects.get(&planned.plan.adapter)?;
        let sql = planned.plan.sql_with_limit(planned.limit, &dialect)?;
        Ok(SampleStatement {
            field_uid: field.uid.clone(),
            field_name: field.name.clone(),
            datasource_uid: planned.plan.datasource_uid.clone(),
            sql,
            own_sql: false,
            sample_size: size,
            capped_from: None,
            key: std::sync::OnceLock::new(),
        })
    }

    /// How long a sample of `field` read from `datasource_uid` is good
    /// for, and who said: the field, its datasource's entry, or nobody.
    pub fn sample_expiry_of(&self, field: &Field, datasource_uid: &str) -> (SampleExpiry, &'static str) {
        if let Some(e) = field.sample_expiry.as_deref().and_then(|t| SampleExpiry::parse(t).ok()) {
            return (e, "field");
        }
        let said = self.datasource(datasource_uid).and_then(|d| d.connection.get("sample_expiry")).and_then(|v| match v {
            Value::String(s) => SampleExpiry::parse(s).ok(),
            other => SampleExpiry::parse(&other.to_string()).ok(),
        });
        match said {
            Some(e) => (e, "datasource"),
            None => (SampleExpiry::DEFAULT, "default"),
        }
    }

    /// Whether a read may start a sample on `datasource_uid` unasked:
    /// its entry's `autosample`, on unless it says otherwise.
    pub fn autosample_of(&self, datasource_uid: &str) -> bool {
        match self.datasource(datasource_uid).and_then(|d| d.connection.get("autosample")) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => !matches!(s.trim().to_lowercase().as_str(), "false" | "no" | "0" | "off"),
            Some(Value::Number(n)) => n.as_i64() != Some(0),
            _ => true,
        }
    }

    /// The dimensions the model lets a server sample.
    pub fn sampled_dimensions(&self) -> impl Iterator<Item = &Field> {
        self.semantic().fields().iter().filter(|f| f.is_dimension() && f.enable_sampling)
    }
}

/// How a statement's rows become a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// The planner's: the value first, the count last, most frequent
    /// first, and more than `size` values when the column has more.
    Planned { size: usize },
    /// A modeller's `sample_sql`: the value first, a count second when
    /// there is one and it is a number, in the statement's own order,
    /// and more than `size` values when it has more.
    Own { size: usize },
}

impl Shape {
    /// How many values the sample keeps.
    pub fn size(self) -> usize {
        match self {
            Shape::Planned { size } | Shape::Own { size } => size,
        }
    }

    /// The most rows that are read of its statement's result.
    pub fn rows_read(self) -> usize {
        rows_read(self.size())
    }
}

/// What a sample's rows say about its column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Every value the column has is in the list.
    pub complete: bool,
    /// How many values the column has, when the list is complete.
    pub distinct: Option<u64>,
    /// Rows whose value is null: a null is not a value, so it is left
    /// out of the list and counted here. Unknown when the list was cut
    /// before the null group was seen, or the sample has no counts.
    pub nulls: Option<i64>,
    /// The rows the listed values account for: the sum of their counts.
    pub rows: Option<i64>,
}

/// How a search term is matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// Values that hold the term anywhere.
    Contains,
    /// Values that are the term or start with it.
    Prefix,
}

/// A sample ready to serve.
///
/// The rows are kept as the text a response sends, `[value, n]` each,
/// in one buffer with an offset per row, so a page is a slice of it
/// joined with commas and no value is parsed or written again to
/// answer. Each value is folded to lower case once, in a second buffer,
/// which is what a search reads; and a permutation of the rows sorted
/// by folded value makes a prefix two binary searches.
#[derive(Debug)]
pub struct LoadedSample {
    text: Vec<u8>,
    starts: Vec<u32>,
    folded: Vec<u8>,
    folded_starts: Vec<u32>,
    sorted: Vec<u32>,
    stats: Stats,
    first_page: Vec<u8>,
}

/// Values on a page when a read does not say.
pub const PAGE: usize = 100;
/// The most one page may hold.
pub const PAGE_MAX: usize = 10_000;

/// A count as a result row holds one: a number, or text that is one.
fn count_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f as i64),
        _ => None,
    }
}

/// What a search reads of a value: its text, in lower case.
fn fold(v: &Value) -> String {
    match v {
        Value::String(s) => s.to_lowercase(),
        other => other.to_string().to_lowercase(),
    }
}

impl LoadedSample {
    /// Reads a statement's rows, each a JSON array as a result keeps
    /// it, into a sample. A line that is not a row is an error: the
    /// file is not what it should be.
    ///
    /// At most [`Shape::rows_read`] rows are read, and the first `size`
    /// of them that hold a value are the sample. The list is whole when
    /// the statement returned fewer rows than it was limited to and no
    /// more values than the sample keeps: a null row is not a value, so
    /// it never takes the place of one, nor of the row that says the
    /// list was cut.
    pub fn build<'a>(lines: impl Iterator<Item = &'a [u8]>, shape: Shape) -> std::result::Result<LoadedSample, String> {
        // The rows first, so the shape of the whole is known before any
        // of it is written: whether the list was cut, and whether a
        // `sample_sql` gave counts at all.
        let (size, most) = (shape.size(), shape.rows_read());
        let mut rows: Vec<(Value, Option<Value>)> = Vec::new();
        for line in lines {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if rows.len() == most {
                break;
            }
            let mut cells: Vec<Value> = serde_json::from_slice(line).map_err(|e| format!("a row of the sample is not a row: {e}"))?;
            let count = match shape {
                // The planner lays the dimension first and the count
                // last, whatever either is called.
                Shape::Planned { .. } => (cells.len() > 1).then(|| cells.pop()).flatten(),
                Shape::Own { .. } => (cells.len() > 1).then(|| cells.swap_remove(1)),
            };
            if cells.is_empty() {
                return Err("a row of the sample has no value".into());
            }
            rows.push((cells.swap_remove(0), count));
        }
        // Every row the statement was let return came back: there may
        // be more behind them.
        let full = rows.len() == most;
        // A `sample_sql` has counts when its second column is a number
        // on every row that has a value there.
        let counted = match shape {
            Shape::Planned { .. } => true,
            Shape::Own { .. } => {
                let mut seen = false;
                let all = rows.iter().all(|(_, n)| match n {
                    None => false,
                    Some(Value::Null) => true,
                    Some(n) => {
                        seen = true;
                        count_of(n).is_some()
                    }
                });
                all && seen
            }
        };
        let mut loaded = LoadedSample {
            text: Vec::new(),
            starts: vec![0],
            folded: Vec::new(),
            folded_starts: vec![0],
            sorted: Vec::new(),
            stats: Stats::default(),
            first_page: Vec::new(),
        };
        let (mut total, mut nulls, mut values) = (0i64, None, 0usize);
        for (value, n) in rows {
            let n = if counted { n.as_ref().and_then(count_of) } else { None };
            if value.is_null() {
                if counted {
                    nulls = Some(nulls.unwrap_or(0) + n.unwrap_or(0));
                }
                continue;
            }
            values += 1;
            // Past the sample's size a value is only counted: it says
            // the list was cut.
            if values > size {
                continue;
            }
            total = total.saturating_add(n.unwrap_or(0));
            loaded.text.push(b'[');
            serde_json::to_writer(&mut loaded.text, &value).map_err(|e| e.to_string())?;
            loaded.text.push(b',');
            match n {
                Some(n) => loaded.text.extend_from_slice(n.to_string().as_bytes()),
                None => loaded.text.extend_from_slice(b"null"),
            }
            loaded.text.push(b']');
            loaded.starts.push(u32::try_from(loaded.text.len()).map_err(|_| "the sample is too large to hold")?);
            loaded.folded.extend_from_slice(fold(&value).as_bytes());
            loaded.folded_starts.push(u32::try_from(loaded.folded.len()).map_err(|_| "the sample is too large to hold")?);
        }
        let count = loaded.len();
        let mut sorted: Vec<u32> = (0..count as u32).collect();
        sorted.sort_unstable_by(|a, b| loaded.folded_of(*a as usize).cmp(loaded.folded_of(*b as usize)).then(a.cmp(b)));
        loaded.sorted = sorted;
        let complete = !full && values <= size;
        loaded.stats = Stats {
            complete,
            distinct: complete.then_some(count as u64),
            nulls: if !counted {
                None
            } else if complete {
                Some(nulls.unwrap_or(0))
            } else {
                nulls
            },
            rows: counted.then_some(total),
        };
        loaded.first_page = loaded.page(0, PAGE).0;
        Ok(loaded)
    }

    /// How many values it holds.
    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The memory it takes, near enough to count against a cap.
    pub fn bytes(&self) -> usize {
        self.text.len() + self.folded.len() + self.first_page.len() + (self.starts.len() + self.folded_starts.len() + self.sorted.len()) * 4
    }

    fn folded_of(&self, i: usize) -> &[u8] {
        &self.folded[self.folded_starts[i] as usize..self.folded_starts[i + 1] as usize]
    }

    fn row(&self, i: usize) -> &[u8] {
        &self.text[self.starts[i] as usize..self.starts[i + 1] as usize]
    }

    /// The first page at the default size, as [`LoadedSample::page`] gives
    /// it, made once.
    pub fn first_page(&self) -> &[u8] {
        &self.first_page
    }

    /// A page of the rows in the sample's order, joined with commas:
    /// what goes between the brackets of a `values` array. And how many
    /// rows it holds.
    pub fn page(&self, offset: usize, limit: usize) -> (Vec<u8>, usize) {
        let from = offset.min(self.len());
        let to = from.saturating_add(limit).min(self.len());
        let mut out = Vec::with_capacity((self.starts[to] - self.starts[from]) as usize + (to - from));
        for i in from..to {
            if i > from {
                out.push(b',');
            }
            out.extend_from_slice(self.row(i));
        }
        (out, to - from)
    }

    /// The rows a term keeps, best first: values equal to it, then
    /// those that start with it, then those with a word that starts
    /// with it, then the rest that hold it; in the sample's order
    /// within each. [`Match::Prefix`] keeps the first two.
    pub fn search(&self, q: &str, how: Match) -> Vec<u32> {
        let needle = q.trim().to_lowercase();
        let needle = needle.as_bytes();
        if needle.is_empty() {
            return (0..self.len() as u32).collect();
        }
        let mut ranked: Vec<(u8, u32)> = match how {
            Match::Prefix => {
                // Every value that starts with the term is one run of
                // the sorted permutation.
                let from = self.sorted.partition_point(|i| self.folded_of(*i as usize) < needle);
                self.sorted[from..]
                    .iter()
                    .take_while(|i| self.folded_of(**i as usize).starts_with(needle))
                    .map(|i| (u8::from(self.folded_of(*i as usize).len() != needle.len()), *i))
                    .collect()
            }
            Match::Contains => (0..self.len() as u32)
                .filter_map(|i| {
                    let value = self.folded_of(i as usize);
                    let at = find(value, needle)?;
                    let rank = if at == 0 && value.len() == needle.len() {
                        0
                    } else if at == 0 {
                        1
                    } else if word_start(value, needle) {
                        2
                    } else {
                        3
                    };
                    Some((rank, i))
                })
                .collect(),
        };
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, i)| i).collect()
    }

    /// The rows named, joined with commas, as [`LoadedSample::page`] joins
    /// them.
    pub fn rows_of(&self, rows: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for (at, i) in rows.iter().enumerate() {
            if at > 0 {
                out.push(b',');
            }
            out.extend_from_slice(self.row(*i as usize));
        }
        out
    }
}

/// Where `needle` first lies in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut at = 0;
    while at <= last {
        at += hay[at..=last].iter().position(|b| *b == first)?;
        if &hay[at..at + needle.len()] == needle {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Whether `needle` lies in `hay` at the start of a word: after
/// anything that is not a letter or a digit.
fn word_start(hay: &[u8], needle: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find(&hay[from..], needle) {
        let at = from + at;
        if at == 0 || !hay[at - 1].is_ascii_alphanumeric() && hay[at - 1] < 0x80 {
            return true;
        }
        from = at + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(lines: &[&str], shape: Shape) -> LoadedSample {
        LoadedSample::build(lines.iter().map(|l| l.as_bytes()), shape).expect("a sample")
    }

    fn page(l: &LoadedSample, offset: usize, limit: usize) -> String {
        String::from_utf8(l.page(offset, limit).0).unwrap()
    }

    #[test]
    fn a_complete_list_knows_its_column() {
        let l = loaded(&[r#"["Books",5]"#, r#"["Music",3]"#, r#"["Shoes",1]"#], Shape::Planned { size: 10 });
        assert_eq!(l.len(), 3);
        assert_eq!(l.stats(), Stats { complete: true, distinct: Some(3), nulls: Some(0), rows: Some(9) });
        assert_eq!(page(&l, 0, 10), r#"["Books",5],["Music",3],["Shoes",1]"#);
    }

    #[test]
    fn a_cut_list_drops_its_last_row_and_says_so() {
        let l = loaded(&[r#"["a",5]"#, r#"["b",3]"#, r#"["c",1]"#], Shape::Planned { size: 2 });
        assert_eq!(l.len(), 2);
        assert_eq!(l.stats(), Stats { complete: false, distinct: None, nulls: None, rows: Some(8) });
        // One row fewer than asked for is every value there is.
        let whole = loaded(&[r#"["a",5]"#, r#"["b",3]"#], Shape::Planned { size: 2 });
        assert!(whole.stats().complete);
    }

    #[test]
    fn the_null_group_is_counted_and_not_listed() {
        let l = loaded(&[r#"["a",5]"#, "[null,4]", r#"["b",3]"#], Shape::Planned { size: 10 });
        assert_eq!(page(&l, 0, 10), r#"["a",5],["b",3]"#);
        assert_eq!(l.stats(), Stats { complete: true, distinct: Some(2), nulls: Some(4), rows: Some(8) });
        // Seen in a cut list, it is still known.
        let cut = loaded(&["[null,9]", r#"["a",5]"#, r#"["b",3]"#, r#"["c",1]"#], Shape::Planned { size: 2 });
        assert_eq!((cut.len(), cut.stats().nulls, cut.stats().complete), (2, Some(9), false));
    }

    /// The null group is a row and not a value: it takes the place of
    /// no value, and does not make a whole list look cut.
    #[test]
    fn the_null_group_does_not_count_toward_the_cut() {
        // Three values and the null group, at a size of three: all of
        // them, wherever the null group falls.
        for lines in [
            [r#"["A",10]"#, r#"["B",5]"#, "[null,4]", r#"["C",2]"#],
            ["[null,40]", r#"["A",10]"#, r#"["B",5]"#, r#"["C",2]"#],
            [r#"["A",10]"#, r#"["B",5]"#, r#"["C",2]"#, "[null,1]"],
        ] {
            let l = loaded(&lines, Shape::Planned { size: 3 });
            assert_eq!(page(&l, 0, 10), r#"["A",10],["B",5],["C",2]"#, "{lines:?}");
            let nulls = lines.iter().find_map(|l| l.strip_prefix("[null,")).map(|n| n.trim_end_matches(']').parse().unwrap());
            assert_eq!(l.stats(), Stats { complete: true, distinct: Some(3), nulls, rows: Some(17) }, "{lines:?}");
        }
        // Four values at a size of three are cut, null group or none.
        let cut = loaded(&[r#"["A",10]"#, r#"["B",5]"#, "[null,4]", r#"["C",2]"#, r#"["D",1]"#], Shape::Planned { size: 3 });
        assert_eq!((page(&cut, 0, 10).as_str(), cut.stats().complete), (r#"["A",10],["B",5],["C",2]"#, false));
        assert_eq!(cut.stats(), Stats { complete: false, distinct: None, nulls: Some(4), rows: Some(17) });
        let cut =
            loaded(&[r#"["A",10]"#, r#"["B",5]"#, r#"["C",2]"#, r#"["D",1]"#, r#"["E",1]"#, r#"["F",1]"#], Shape::Planned { size: 3 });
        assert_eq!((cut.len(), cut.stats().complete, cut.stats().nulls), (3, false, None), "no row past the limit is read");
    }

    /// A `sample_sql` is read under the same rule, and one that returns
    /// several null rows is whole only when the statement ran out.
    #[test]
    fn a_sample_sql_is_cut_at_its_size() {
        let l = loaded(&[r#"["b",2]"#, r#"["a",7]"#, r#"["c",1]"#], Shape::Own { size: 2 });
        assert_eq!((page(&l, 0, 5).as_str(), l.stats().complete, l.stats().rows), (r#"["b",2],["a",7]"#, false, Some(9)));
        let whole = loaded(&[r#"["b"]"#, "[null]", r#"["a"]"#], Shape::Own { size: 2 });
        assert_eq!((whole.len(), whole.stats().complete, whole.stats().distinct), (2, true, Some(2)));
        // As many rows as it was let return: there may be more.
        let full = loaded(&[r#"["b"]"#, "[null]", "[null]", r#"["a"]"#], Shape::Own { size: 2 });
        assert_eq!((full.len(), full.stats().complete), (2, false));
    }

    #[test]
    fn a_planned_row_is_read_by_position_whatever_else_it_holds() {
        // A count that came back as text, a number for a value, and a
        // column between the two.
        let l = loaded(&[r#"[2024,"x","7"]"#, r#"[2023,"y",2.0]"#], Shape::Planned { size: 5 });
        assert_eq!(page(&l, 0, 5), "[2024,7],[2023,2]");
        assert_eq!(l.search("202", Match::Prefix), [0, 1], "numbers are searched as their text");
    }

    #[test]
    fn a_sample_sql_with_one_column_has_no_counts() {
        let l = loaded(&[r#"["b"]"#, r#"["a"]"#, "[null]"], Shape::Own { size: 100 });
        assert_eq!(page(&l, 0, 5), r#"["b",null],["a",null]"#, "in the statement's order");
        assert_eq!(l.stats(), Stats { complete: true, distinct: Some(2), nulls: None, rows: None });
    }

    #[test]
    fn a_sample_sql_with_a_count_keeps_it_and_ignores_the_rest() {
        let l = loaded(&[r#"["b",2,"extra"]"#, r#"["a",7,"more"]"#, "[null,1,null]"], Shape::Own { size: 100 });
        assert_eq!(page(&l, 0, 5), r#"["b",2],["a",7]"#);
        assert_eq!(l.stats(), Stats { complete: true, distinct: Some(2), nulls: Some(1), rows: Some(9) });
    }

    #[test]
    fn a_sample_sql_whose_second_column_is_not_a_number_has_no_counts() {
        let l = loaded(&[r#"["CA","California"]"#, r#"["NY","New York"]"#], Shape::Own { size: 100 });
        assert_eq!(page(&l, 0, 5), r#"["CA",null],["NY",null]"#);
        assert_eq!(l.stats().rows, None);
    }

    #[test]
    fn pages_cover_a_sample_exactly_once() {
        let lines: Vec<String> = (0..25).map(|i| format!(r#"["v{i:02}",{}]"#, 100 - i)).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let l = loaded(&refs, Shape::Planned { size: 100 });
        let mut seen = Vec::new();
        let mut offset = 0;
        loop {
            let (bytes, n) = l.page(offset, 10);
            if n == 0 {
                break;
            }
            let rows: Vec<(String, i64)> = serde_json::from_slice(&[b"[".as_slice(), &bytes, b"]"].concat()).unwrap();
            seen.extend(rows.into_iter().map(|r| r.0));
            offset += n;
        }
        assert_eq!(seen, (0..25).map(|i| format!("v{i:02}")).collect::<Vec<_>>());
        assert_eq!(l.page(99, 10).1, 0, "past the end is an empty page");
    }

    #[test]
    fn a_search_is_ordered_by_how_well_it_matches() {
        let l = loaded(
            &[r#"["New York",9]"#, r#"["York",8]"#, r#"["Yorkshire",7]"#, r#"["Newyorker",6]"#, r#"["Boston",5]"#, r#"["YORK-ish",4]"#],
            Shape::Planned { size: 100 },
        );
        let names = |rows: Vec<u32>| -> Vec<String> {
            rows.iter().map(|i| serde_json::from_slice::<(String, i64)>(l.row(*i as usize)).unwrap().0).collect()
        };
        assert_eq!(names(l.search(" york ", Match::Contains)), ["York", "Yorkshire", "YORK-ish", "New York", "Newyorker"]);
        assert_eq!(names(l.search("YORK", Match::Prefix)), ["York", "Yorkshire", "YORK-ish"]);
        assert!(l.search("zzz", Match::Contains).is_empty());
        assert_eq!(l.search("", Match::Contains).len(), 6, "no term keeps everything");
        assert_eq!(String::from_utf8(l.rows_of(&[4, 1])).unwrap(), r#"["Boston",5],["York",8]"#);
    }

    #[test]
    fn a_line_that_is_not_a_row_is_refused() {
        assert!(LoadedSample::build([b"not json".as_slice()].into_iter(), Shape::Own { size: 100 }).is_err());
        assert!(LoadedSample::build([b"[]".as_slice()].into_iter(), Shape::Own { size: 100 }).is_err());
    }
}
