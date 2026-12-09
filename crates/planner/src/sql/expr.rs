//! Rewrites inside user SQL fragments: qualifying column references with a
//! table alias, and substituting `[Entity]@m` references.

use regex::Regex;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use zsql_dialect::Dialect;

pub use zsql_spec::expr::{literal_pattern, quote_pair};

/// Rails `ExpressionParser.qualify`: every column reference in `sql` gets the
/// table alias. Each column is applied once and the pass is idempotent, so a
/// column repeated in the list is harmless.
pub fn qualify(sql: &str, columns: &[String], dialect: &Dialect, table_alias: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut acc = sql.to_string();
    for col in columns {
        if seen.contains(&col.as_str()) {
            continue;
        }
        seen.push(col);
        acc = column_gsub(&acc, col, dialect, table_alias);
    }
    acc
}

/// Rails `ExpressionParser.column_gsub`: qualifies one column reference with
/// `table_alias`, walking the SQL token by token so that
/// - a quoted identifier is one opaque unit, matched whole and case-sensitively,
///   and its interior is never touched (`"Enrollment (K-12)"` stays intact);
/// - a bare word matches case-insensitively, but never when it is a function
///   call (`date(...)` beside a `Date` column) or already qualified (`T0.date`);
/// - string literals pass through untouched.
pub fn column_gsub(sql: &str, col: &str, dialect: &Dialect, table_alias: &str) -> String {
    let (open, close) = quote_pair(dialect.get("quote").and_then(|v| v.as_str()).unwrap_or(""));
    let qualified = format!("{}.{}", table_alias, dialect.quote(col).unwrap_or_else(|_| format!("\"{col}\"")));
    let re = token_regex(&open, &close);
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for caps in re.captures_iter(sql) {
        let m = caps.get(0).unwrap();
        out.push_str(&sql[last..m.start()]);
        last = m.end();
        let after_dot = sql[..m.start()].ends_with('.');
        let replacement = if after_dot {
            None
        } else if let Some(ident) = caps.name("ident") {
            (ident.as_str() == col).then_some(&qualified)
        } else if let Some(word) = caps.name("word") {
            (caps.name("call").is_none() && word.as_str().eq_ignore_ascii_case(col)).then_some(&qualified)
        } else {
            None
        };
        out.push_str(replacement.map(String::as_str).unwrap_or(m.as_str()));
    }
    out.push_str(&sql[last..]);
    out
}

/// One token at a time: a string literal, a quoted identifier, or a bare word
/// (with a trailing paren captured when it is a call). One regex per quote
/// pair, compiled once: the same few pairs serve every expression.
fn token_regex(open: &str, close: &str) -> Arc<Regex> {
    static CACHE: LazyLock<Mutex<HashMap<(String, String), Arc<Regex>>>> = LazyLock::new(Default::default);
    let key = (open.to_string(), close.to_string());
    if let Some(re) = CACHE.lock().unwrap().get(&key) {
        return re.clone();
    }
    let (o, c) = (regex::escape(open), regex::escape(close));
    let pattern = format!(
        r"{lit}|{o}(?P<ident>(?:[^{c}]|{c}{c})+){c}|(?P<word>\b[a-zA-Z_][a-zA-Z0-9_]*\b)(?P<call>\s*\()?",
        lit = literal_pattern(open)
    );
    let re = Arc::new(Regex::new(&pattern).expect("token regex"));
    CACHE.lock().unwrap().insert(key, re.clone());
    re
}

/// Rails `ExpressionParser.entity_gsub`: `[Name]`, `[Name]@m`, `[Name]@d`
/// (case-insensitive, inner whitespace tolerated) become the replacement.
/// A hand-rolled scan: this runs once per reference of every calculation
/// rendered, and compiling a regex per call dominated SQL generation.
pub fn entity_gsub(sql: &str, entity_name: &str, replacement: &str) -> String {
    let wanted = entity_name.trim();
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(open) = rest.find('[') {
        let Some(close_rel) = rest[open + 1..].find(']') else { break };
        let close = open + 1 + close_rel;
        let inner = rest[open + 1..close].trim();
        if inner.eq_ignore_ascii_case(wanted) || inner.to_lowercase() == wanted.to_lowercase() {
            out.push_str(&rest[..open]);
            out.push_str(replacement);
            let mut after = close + 1;
            // An optional `@m`/`@d` suffix belongs to the reference.
            let tail = &rest.as_bytes()[after..];
            if tail.len() >= 2 && tail[0] == b'@' && matches!(tail[1], b'm' | b'd' | b'M' | b'D') {
                after += 2;
            }
            rest = &rest[after..];
        } else {
            out.push_str(&rest[..close + 1]);
            rest = &rest[close + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// `sql` as an operand of a larger formula: in parentheses unless it is
/// surely a single term, so the formula's operators cannot reach into it.
/// `[Gross Value] / [Baskets]` over `sum(a) + sum(b)` is otherwise
/// `sum(a) + sum(b) / count(...)`. Doubt wraps, since a needless pair
/// changes nothing; a comment runs to the end of its line, so the closing
/// parenthesis goes on a line of its own after one.
pub fn as_operand(sql: &str) -> String {
    let s = sql.trim();
    if s.is_empty() || single_term(s) {
        return s.to_string();
    }
    if s.contains("--") {
        format!("({s}\n)")
    } else {
        format!("({s})")
    }
}

/// Whether `sql` is one term whatever surrounds it: a number, a string, a
/// name (`T0."a b"`, `x.y`), a call (`sum(x)`, `s.f(a, ')')`), or one pair
/// of parentheses around everything. Anything else, an operator, a space,
/// `::`, `CASE … END`, `OVER (…)`, a sign, is not.
///
/// Quoted text is read both as standard SQL (a doubled quote escapes one)
/// and with backslash escapes as BigQuery and MySQL have them. Only a
/// term under both readings is one, so no dialect's quoting fools it: a
/// misreading ends a run too early or never, and either leaves text over.
pub fn single_term(sql: &str) -> bool {
    let s = sql.trim();
    !s.is_empty() && term_end(s, false) == Some(s.len()) && term_end(s, true) == Some(s.len())
}

/// Where the one term at the start of `s` ends, or `None` when `s` does not
/// start with one: a string, a number, a parenthesized group, or a dotted
/// name with at most one call after it.
fn term_end(s: &str, backslash: bool) -> Option<usize> {
    let b = s.as_bytes();
    match b[0] {
        b'\'' => quoted(b, 0, b'\'', backslash),
        b'(' => group(b, 0, backslash),
        _ => {
            let mut i = 0;
            loop {
                i = name_part(b, i, backslash)?;
                if b.get(i) == Some(&b'.') {
                    i += 1;
                    continue;
                }
                break;
            }
            if b.get(i) == Some(&b'(') {
                i = group(b, i, backslash)?;
            }
            Some(i)
        }
    }
}

/// One part of a dotted name at `i`: a quoted identifier or a run of word
/// characters (which also covers a number, `1.5` being two parts).
fn name_part(b: &[u8], i: usize, backslash: bool) -> Option<usize> {
    match b.get(i)? {
        b'"' => quoted(b, i, b'"', backslash),
        b'`' => quoted(b, i, b'`', backslash),
        b'[' => quoted(b, i, b']', false),
        c if is_word(*c) => Some(i + b[i..].iter().take_while(|c| is_word(**c)).count()),
        _ => None,
    }
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// The end of the quoted run opening at `i`, past its closing `close`; a
/// doubled `close` is one escaped character. `None` when it never closes.
fn quoted(b: &[u8], i: usize, close: u8, backslash: bool) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        if backslash && b[j] == b'\\' {
            j += 2;
            continue;
        }
        if b[j] == close {
            if b.get(j + 1) == Some(&close) {
                j += 2;
                continue;
            }
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

/// The end of the parenthesized group opening at `i`, past its matching
/// `)`, stepping over strings and quoted names inside. `None` when it
/// never closes.
fn group(b: &[u8], i: usize, backslash: bool) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while j < b.len() {
        match b[j] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            b'\'' => {
                j = quoted(b, j, b'\'', backslash)?;
                continue;
            }
            b'"' => {
                j = quoted(b, j, b'"', backslash)?;
                continue;
            }
            b'`' => {
                j = quoted(b, j, b'`', backslash)?;
                continue;
            }
            _ => {}
        }
        j += 1;
    }
    None
}

pub use zsql_spec::expr::{has_aggregates, parse_refs, ungroupable};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_terms_stay_bare() {
        for s in [
            "x",
            "T0.\"sales_value\"",
            "T0.\"a + b\"",
            "A0.msr8511a3f",
            "`proj.ds.t`.`col`",
            "T0.[sales value]",
            "\"we\"\"ird\"",
            "42",
            "1.5",
            "1e5",
            "'a + b'",
            "'it''s'",
            "sum(T0.\"sales_value\")",
            "count(distinct T0.\"basket_id\")",
            "sum(a + b)",
            "coalesce(sum(a), 0)",
            "concat_ws(' ', T0.\"first\", T0.\"last\")",
            "f(')')",
            "f('(')",
            "f(\"a)b\")",
            "f(`a)b`)",
            "f('it''s )')",
            "s.f(x)",
            "CAST(x AS INT)",
            "(a + b)",
            "((a) + (b))",
            "  sum(x)  ",
            "größe",
        ] {
            assert!(single_term(s), "{s:?} is one term");
            assert_eq!(as_operand(s), s.trim(), "{s:?} stays bare");
        }
    }

    #[test]
    fn compound_sql_is_wrapped() {
        for s in [
            "sum(a) + sum(b)",
            "a + b",
            "a+b",
            "a - b",
            "a * b",
            "a || b",
            "(a) + (b)",
            "(a + b) * (c + d)",
            "f(a) + g(b)",
            "f(a)(b)",
            "f (a)",
            "-x",
            "-1",
            "+x",
            "NOT x",
            "x IS NULL",
            "a AND b",
            "a = b",
            "x::int",
            "(a + b)::int",
            "CASE WHEN a THEN 1 ELSE 0 END",
            "sum(a) OVER (PARTITION BY b)",
            "a.b + 1",
            "T0.\"x\" / 2",
            "DATE '2020-01-01'",
            "INTERVAL '1 day'",
            "x[1]",
            "ARRAY[1, 2]",
            "f(x)[1]",
            "?",
            ":p",
            "@p",
            "f(a",
            "'unclosed",
            "\"unclosed",
            "(a",
            "a)",
            // A misread string must not make one term of two.
            "f('\\') + g('x')",
            "f('it\\'s') + g(')')",
            "f(\"a\\\") + g(\"b\")",
            "'a' || 'b'",
            "'it''s' || 'x'",
        ] {
            assert!(!single_term(s), "{s:?} is not one term");
            assert_eq!(as_operand(s), format!("({})", s.trim()), "{s:?} is wrapped");
        }
    }

    #[test]
    fn a_trailing_comment_does_not_swallow_the_parenthesis() {
        assert_eq!(as_operand("a + b -- the total"), "(a + b -- the total\n)");
        assert_eq!(as_operand(""), "");
    }

    #[test]
    fn qualifies_bare_and_quoted() {
        let d = zsql_dialect::Dialects::builtin().get("postgres").unwrap();
        assert_eq!(column_gsub("sum(ws_net_paid)", "ws_net_paid", &d, "T0"), "sum(T0.\"ws_net_paid\")");
        assert_eq!(column_gsub("\"limit\" + 1", "limit", &d, "T1"), "T1.\"limit\" + 1");
        assert_eq!(column_gsub("ws_net_paid_inc_tax", "ws_net_paid", &d, "T0"), "ws_net_paid_inc_tax");
    }

    #[test]
    fn quoted_identifiers_are_opaque_and_calls_are_not_columns() {
        let d = zsql_dialect::Dialects::builtin().get("postgres").unwrap();
        assert_eq!(column_gsub("\"Enrollment (K-12)\"", "Enrollment (K-12)", &d, "T0"), "T0.\"Enrollment (K-12)\"");
        assert_eq!(column_gsub("\"Enrollment (K-12)\"", "K", &d, "T0"), "\"Enrollment (K-12)\"");
        assert_eq!(column_gsub("date(substr(\"Date\", 1, 4) || '-01')", "Date", &d, "T0"), "date(substr(T0.\"Date\", 1, 4) || '-01')");
        assert_eq!(column_gsub("T0.date + 1", "date", &d, "T0"), "T0.date + 1");
        assert_eq!(column_gsub("'date' || date", "date", &d, "T0"), "'date' || T0.\"date\"");
        let twice = qualify("\"date\" || \"date\"", &["date".to_string(), "date".to_string()], &d, "T0");
        assert_eq!(twice, "T0.\"date\" || T0.\"date\"");
        assert_eq!(qualify(&twice, &["date".to_string()], &d, "T0"), twice);
    }

    #[test]
    fn entity_references_are_replaced_whole() {
        assert_eq!(entity_gsub("sum([Net Paid]@m) / [ net paid ]", "net paid", "X"), "sum(X) / X");
        assert_eq!(entity_gsub("[Other]@d + [Net Paid]", "Net Paid", "X"), "[Other]@d + X");
        assert_eq!(entity_gsub("no refs here", "Net Paid", "X"), "no refs here");
        assert_eq!(entity_gsub("[Net Paid]@M@d", "Net Paid", "X"), "X@d");
    }

    #[test]
    fn backtick_dialect_treats_double_quotes_as_literals() {
        let d = zsql_dialect::Dialects::builtin().get("mysql").unwrap();
        assert_eq!(column_gsub("`date` || \"date\"", "date", &d, "T0"), "T0.`date` || \"date\"");
    }
}
