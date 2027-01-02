//! Rewrites inside user SQL fragments: qualifying column references with a
//! table alias, and substituting `[Entity]@m` references.

use zsql_dialect::Dialect;
use zsql_spec::expr::{not_column_positions, tokenize, TokenKind};

pub use zsql_spec::expr::{literal_pattern, quote_pair};

/// Rails `ExpressionParser.qualify`: every column reference in `sql` gets the
/// table alias, in one pass over the tokens the expression parser reads, so
/// the two agree on what is a column:
/// - a quoted identifier is one opaque unit, matched whole and case-sensitively,
///   and its interior is never touched (`"Enrollment (K-12)"` stays intact);
/// - a bare word matches case-insensitively, but never when it is a function
///   call (`date(...)` beside a `Date` column), already qualified (`T0.date`),
///   a type (`cast(x as HyperLogLog)`, `x::hll`), part of a dotted function
///   name (`HLL_COUNT.MERGE(`) or a lambda's parameter (`t -> t > 0`);
/// - string literals and comments pass through untouched.
///
/// Idempotent, so a column repeated in the list, or a second pass, is harmless.
pub fn qualify(sql: &str, columns: &[String], dialect: &Dialect, table_alias: &str) -> String {
    let tokens = tokenize(sql, dialect.get("quote").and_then(|v| v.as_str()).unwrap_or(""));
    let not_column = not_column_positions(&tokens);
    let mut out = String::with_capacity(sql.len() + 16);
    let mut last = 0;
    for (i, tok) in tokens.iter().enumerate() {
        if not_column[i] {
            continue;
        }
        let col = match &tok.kind {
            TokenKind::QuotedIdent(ident) => columns.iter().find(|c| *c == ident),
            TokenKind::Word(w) if !matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen)) => {
                columns.iter().find(|c| c.eq_ignore_ascii_case(w))
            }
            _ => None,
        };
        if let Some(col) = col {
            out.push_str(&sql[last..tok.start]);
            out.push_str(table_alias);
            out.push('.');
            out.push_str(&dialect.quote(col).unwrap_or_else(|_| format!("\"{col}\"")));
            last = tok.end;
        }
    }
    out.push_str(&sql[last..]);
    out
}

/// Rails `ExpressionParser.column_gsub`: qualifies one column, as `qualify`.
pub fn column_gsub(sql: &str, col: &str, dialect: &Dialect, table_alias: &str) -> String {
    qualify(sql, &[col.to_string()], dialect, table_alias)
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
/// changes nothing; a comment runs to the end of its line (`--`, and `#`
/// in MySQL), so the closing parenthesis goes on a line of its own after
/// one.
pub fn as_operand(sql: &str) -> String {
    let s = sql.trim();
    if s.is_empty() || single_term(s) {
        return s.to_string();
    }
    if s.contains("--") || s.contains('#') {
        format!("({s}\n)")
    } else {
        format!("({s})")
    }
}

/// `sql` as the field side of a predicate (`= 5`, `IS NULL`, `IN (…)`,
/// `LIKE …`, `BETWEEN …`): in parentheses only when something in it binds
/// no tighter than the predicate does, a comparison, `IS`, `IN`, `LIKE`,
/// `BETWEEN`, `NOT`, `AND` or `OR`, or when it holds a comment. Arithmetic,
/// `||` and calls bind tighter than any predicate and stay bare, so a
/// filter on `a + b` reads as it always has.
pub fn as_comparand(sql: &str) -> String {
    let s = sql.trim();
    if READINGS.iter().any(|r| loose_at_top(s, *r)) {
        as_operand(s)
    } else {
        s.to_string()
    }
}

const LOOSE_WORDS: [&str; 10] = ["is", "in", "like", "ilike", "rlike", "between", "not", "and", "or", "similar"];

/// Whether `s` holds, outside quotes and brackets, an operator that binds
/// no tighter than a comparison; or a comment, or text a scan cannot
/// read, which counts as one.
fn loose_at_top(s: &str, r: Escapes) -> bool {
    let b = s.as_bytes();
    let (mut i, mut depth) = (0usize, 0usize);
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' | b'[' => {
                let close = if c == b'[' { b']' } else { c };
                match quoted(b, i, close, r) {
                    Some(end) => i = end,
                    None => return true,
                }
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'-' if b.get(i + 1) == Some(&b'-') => return true,
            b'/' if b.get(i + 1) == Some(&b'*') => return true,
            b'#' => return true,
            b'$' if b.get(i + 1) == Some(&b'$') => return true,
            b'=' | b'<' | b'>' if depth == 0 => return true,
            b'!' if depth == 0 && b.get(i + 1) == Some(&b'=') => return true,
            _ if depth == 0 && is_word(c as char) => {
                let n: usize = s[i..].chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
                let word = &s[i..i + n];
                // A dotted part (`t.is`) is a name, not the operator.
                let dotted = i > 0 && b[i - 1] == b'.';
                if !dotted && LOOSE_WORDS.iter().any(|w| word.eq_ignore_ascii_case(w)) {
                    return true;
                }
                i += n.max(1);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Puts each `(name, sql)` in for its `[name]` (with any `@m`/`@d`) in one
/// pass over `formula`, so SQL put in is never read again as a reference.
/// Names match as [`entity_gsub`] matches them; the first pair named wins.
/// A `[…]` right after a `.` is a qualified column (`T0.[sales]`), never a
/// reference. Each occurrence is [`as_operand`] unless nothing but a
/// bracket or a comma stands on either side of it, as for the whole
/// formula or a lone argument (`count([Distinct Codes]@d)`), where no
/// operator can reach into it and a fragment that is no expression
/// (`distinct code`) still reads.
pub fn substitute_refs(formula: &str, pairs: &[(String, String)]) -> String {
    let mut out = String::with_capacity(formula.len() + 16);
    let mut rest = formula;
    while let Some(open) = rest.find('[') {
        let Some(close_rel) = rest[open + 1..].find(']') else { break };
        let close = open + 1 + close_rel;
        let qualified = rest[..open].ends_with('.') || (open == 0 && out.ends_with('.'));
        let inner = rest[open + 1..close].trim();
        let found = (!qualified)
            .then(|| {
                pairs.iter().find(|(name, _)| {
                    let wanted = name.trim();
                    inner.eq_ignore_ascii_case(wanted) || inner.to_lowercase() == wanted.to_lowercase()
                })
            })
            .flatten();
        let Some((_, sql)) = found else {
            out.push_str(&rest[..close + 1]);
            rest = &rest[close + 1..];
            continue;
        };
        let mut after = close + 1;
        let tail = &rest.as_bytes()[after..];
        if tail.len() >= 2 && tail[0] == b'@' && matches!(tail[1], b'm' | b'd' | b'M' | b'D') {
            after += 2;
        }
        out.push_str(&rest[..open]);
        let before = out.trim_end().chars().last();
        let next = rest[after..].trim_start().chars().next();
        let delimited = matches!(before, None | Some('(' | ',')) && matches!(next, None | Some(')' | ','));
        if delimited {
            out.push_str(sql);
        } else {
            out.push_str(&as_operand(sql));
        }
        rest = &rest[after..];
    }
    out.push_str(rest);
    out
}

/// How quoted text escapes its quote. A dialect is one of these; reading
/// SQL all three ways and trusting only what all agree on means no
/// dialect's quoting fools a scan: a misreading ends a run too early or
/// never, and either leaves text over.
#[derive(Clone, Copy)]
enum Escapes {
    /// A doubled quote, only: standard SQL.
    Doubled,
    /// A backslash too, in every kind of quote: BigQuery.
    Backslash,
    /// A backslash in single-quoted strings, not in quoted names:
    /// MySQL and Snowflake.
    BackslashInStrings,
}

const READINGS: [Escapes; 3] = [Escapes::Doubled, Escapes::Backslash, Escapes::BackslashInStrings];

impl Escapes {
    fn backslash(self, quote: u8) -> bool {
        match self {
            Escapes::Doubled => false,
            Escapes::Backslash => quote != b']',
            Escapes::BackslashInStrings => quote == b'\'',
        }
    }
}

/// Words that look like a call before a parenthesis but are operators or
/// modifiers: `NOT(a) = b` is `NOT (a = b)`, and `distinct(x)` is no term.
const NOT_CALLS: [&str; 12] = ["not", "distinct", "all", "any", "some", "exists", "unique", "interval", "and", "or", "in", "is"];

/// Whether `sql` is one term whatever surrounds it: a number, a string, a
/// name (`T0."a b"`, `x.y`), a call (`sum(x)`, `s.f(a, ')')`), or one pair
/// of parentheses around everything. Anything else, an operator, a space,
/// `::`, `CASE … END`, `OVER (…)`, a sign, `NOT(x)`, a comment, is not.
/// Quoted text is read every way a dialect may escape it (`Escapes`).
pub fn single_term(sql: &str) -> bool {
    let s = sql.trim();
    !s.is_empty() && READINGS.iter().all(|r| term_end(s, *r) == Some(s.len()))
}

/// Where the one term at the start of `s` ends, or `None` when `s` does not
/// start with one: a string, a number, a parenthesized group, or a dotted
/// name with at most one call after it.
fn term_end(s: &str, r: Escapes) -> Option<usize> {
    let b = s.as_bytes();
    match b[0] {
        b'\'' => quoted(b, 0, b'\'', r),
        b'(' => group(b, 0, r),
        _ => {
            let mut i = 0;
            let mut parts = 0;
            loop {
                i = name_part(s, i, r)?;
                parts += 1;
                if b.get(i) == Some(&b'.') {
                    i += 1;
                    continue;
                }
                break;
            }
            if b.get(i) == Some(&b'(') {
                if parts == 1 && NOT_CALLS.iter().any(|k| s[..i].eq_ignore_ascii_case(k)) {
                    return None;
                }
                i = group(b, i, r)?;
            }
            Some(i)
        }
    }
}

/// One part of a dotted name at `i`: a quoted identifier or a run of word
/// characters (which also covers a number, `1.5` being two parts).
fn name_part(s: &str, i: usize, r: Escapes) -> Option<usize> {
    let b = s.as_bytes();
    match b.get(i)? {
        b'"' => quoted(b, i, b'"', r),
        b'`' => quoted(b, i, b'`', r),
        b'[' => quoted(b, i, b']', r),
        _ => {
            let n: usize = s[i..].chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
            (n > 0).then_some(i + n)
        }
    }
}

/// A character of a bare name: a letter or digit in any script, `_` or
/// `$`. Not a space of any kind, so a no-break space separates as a space
/// does.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The end of the quoted run opening at `i`, past its closing quote; a
/// doubled one is one escaped character. `None` when it never closes.
fn quoted(b: &[u8], i: usize, close: u8, r: Escapes) -> Option<usize> {
    let backslash = r.backslash(close);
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
/// never closes, or holds a comment or a dollar-quoted string, whose
/// parentheses no simple scan can place.
fn group(b: &[u8], i: usize, r: Escapes) -> Option<usize> {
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
            b'\'' | b'"' | b'`' => {
                j = quoted(b, j, b[j], r)?;
                continue;
            }
            b'-' if b.get(j + 1) == Some(&b'-') => return None,
            b'/' if b.get(j + 1) == Some(&b'*') => return None,
            b'#' => return None,
            b'$' if b.get(j + 1) == Some(&b'$') => return None,
            _ => {}
        }
        j += 1;
    }
    None
}

/// A model reference left in planned SQL, `[Name]@d` or `[Name]@m`, as
/// it is written there; `None` when there is none. Strings, quoted names
/// and comments are stepped over, and a reference counts only when every
/// reading of the quotes (`Escapes`) finds it, so text inside a literal
/// in any dialect is never taken for one.
pub fn untranslated_reference(sql: &str) -> Option<String> {
    let found = reference_outside_quotes(sql, Escapes::Doubled)?;
    READINGS[1..].iter().all(|r| reference_outside_quotes(sql, *r).is_some()).then_some(found)
}

fn reference_outside_quotes(sql: &str, r: Escapes) -> Option<String> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut open: Option<usize> = None;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                i = quoted(b, i, b[i], r).unwrap_or(b.len());
                open = None;
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i += b[i..].iter().position(|&c| c == b'\n').unwrap_or(b.len() - i);
                open = None;
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
                open = None;
                continue;
            }
            b'[' => open = Some(i),
            b']' => {
                if let Some(start) = open.take() {
                    if b.get(i + 1) == Some(&b'@') && matches!(b.get(i + 2), Some(b'd' | b'm' | b'D' | b'M')) {
                        let end = i + 3;
                        if sql[end..].chars().next().is_none_or(|c| !is_word(c)) {
                            return Some(sql[start..end].to_string());
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub use zsql_spec::expr::{has_aggregates, parse_refs};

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
            "NOT(a)",
            "not (a)",
            "distinct(x)",
            "EXISTS(a)",
            "abs(a /* ( */) + abs(b /* ) */)",
            "abs(a -- (\n) + abs(b)",
            "f(a # (\n) + g(b)",
            "f($$ ( $$) + g(b)",
            "a\u{a0}OR\u{a0}b",
            "f(\"a\\\") + g(')",
        ] {
            assert!(!single_term(s), "{s:?} is not one term");
            let w = as_operand(s);
            assert!(w == format!("({})", s.trim()) || w == format!("({}\n)", s.trim()), "{s:?} is wrapped: {w:?}");
        }
    }

    #[test]
    fn an_untranslated_reference_is_found_where_sql_would_read_it() {
        for (sql, found) in [
            ("SELECT MAX([Date]@d) AS x", "[Date]@d"),
            ("SELECT [Net Paid]@M FROM t", "[Net Paid]@M"),
            ("SELECT [ Store Net Paid ]@m", "[ Store Net Paid ]@m"),
            ("SELECT 'a' || [Name]@d", "[Name]@d"),
            ("SELECT x -- note\n, [Late]@d", "[Late]@d"),
            ("SELECT f('it''s', [X]@m)", "[X]@m"),
        ] {
            assert_eq!(untranslated_reference(sql).as_deref(), Some(found), "{sql:?}");
        }
        for sql in [
            "SELECT T0.\"d_date\" FROM t",
            "SELECT '[Date]@d' AS label",
            "SELECT 'it''s [Date]@d'",
            "SELECT 'it\\'s [Date]@d'",
            "SELECT \"[Date]@d\" FROM t",
            "SELECT `[Date]@d` FROM t",
            "SELECT x -- [Date]@d\nFROM t",
            "SELECT /* [Date]@d */ x",
            "SELECT T0.[order date] FROM t",
            "SELECT arr[1] FROM t",
            "SELECT x[1]@dev FROM t",
            "SELECT [Date]@date FROM t",
            "",
        ] {
            assert_eq!(untranslated_reference(sql), None, "{sql:?}");
        }
    }

    #[test]
    fn a_predicate_wraps_only_what_binds_looser_than_it() {
        for s in [
            "a + b",
            "a || ' ' || b",
            "sum(a) * 2",
            "x::date",
            "CASE WHEN a THEN 1 END",
            "coalesce(a = b, false)",
            "'a = b'",
            "\"is\"",
            "t.is",
            "T0.\"in\" + 1",
            "isnull_flag",
            "notes",
            "or_count",
        ] {
            assert_eq!(as_comparand(s), s, "{s:?} stays bare");
        }
        for s in [
            "a OR b",
            "a and b",
            "NOT a",
            "NOT(a)",
            "a = b",
            "a <> b",
            "a != b",
            "a < b",
            "a >= b",
            "a IS NULL",
            "a IN (1, 2)",
            "a LIKE 'x%'",
            "a ILIKE 'x%'",
            "a BETWEEN 1 AND 2",
            "a SIMILAR TO 'x'",
            "a /* note */ + b",
            "a + b -- note",
            "'unclosed",
        ] {
            assert!(as_comparand(s).starts_with('('), "{s:?} is wrapped: {}", as_comparand(s));
        }
    }

    #[test]
    fn a_lone_argument_or_whole_formula_stays_bare() {
        let one = |f: &str, n: &str, sql: &str| substitute_refs(f, &[(n.to_string(), sql.to_string())]);
        assert_eq!(one("count([Dist]@d)", "Dist", "distinct x"), "count(distinct x)");
        assert_eq!(one("[G]@m", "G", "a + b"), "a + b");
        assert_eq!(one("f(1, [G], 2)", "G", "a + b"), "f(1, a + b, 2)");
        assert_eq!(one("[G]@m / [N]@m", "G", "a + b"), "(a + b) / [N]@m");
        assert_eq!(one("count(distinct [G]@d)", "G", "a + b"), "count(distinct (a + b))");
        assert_eq!(one("([G]) * 2", "G", "a + b"), "(a + b) * 2");
        assert_eq!(one("[G] * [G]", "g", "a + b"), "(a + b) * (a + b)");
        assert_eq!(one("[G] * 2", "G", "sum(x)"), "sum(x) * 2");
    }

    #[test]
    fn what_is_put_in_is_never_read_again() {
        let pairs = |p: &[(&str, &str)]| p.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        // SQL Server quotes columns in brackets, like a reference.
        let p = pairs(&[("Amount", "T0.[sales] + T0.[disc]"), ("disc", "T0.[disc]"), ("sales", "T0.[sales]")]);
        assert_eq!(
            substitute_refs("[Amount]@d * [disc]@d * [sales]@d + T0.[qty]", &p),
            "(T0.[sales] + T0.[disc]) * T0.[disc] * T0.[sales] + T0.[qty]"
        );
        // A qualified column named like a field is the column.
        assert_eq!(substitute_refs("T0.[sales] + [sales]@d", &pairs(&[("sales", "T1.[s]")])), "T0.[sales] + T1.[s]");
        // A name no pair has is left as it is.
        assert_eq!(substitute_refs("[Other] + 1", &pairs(&[("sales", "x")])), "[Other] + 1");
    }

    #[test]
    fn a_trailing_comment_does_not_swallow_the_parenthesis() {
        assert_eq!(as_operand("a + b -- the total"), "(a + b -- the total\n)");
        assert_eq!(as_operand("a + b # the total"), "(a + b # the total\n)");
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
        assert_eq!(
            column_gsub("sum(case when [Order Date]@d = '2024-01-01' then date end)", "date", &d, "T0"),
            "sum(case when [Order Date]@d = '2024-01-01' then T0.\"date\" end)"
        );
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
    fn types_dotted_calls_and_lambdas_are_left_alone() {
        let b = zsql_dialect::Dialects::builtin();
        let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let trino = b.get("trino").unwrap();
        assert_eq!(
            qualify("cardinality(merge(cast(users as HyperLogLog)))", &cols(&["users"]), &trino, "T0"),
            "cardinality(merge(cast(T0.\"users\" as HyperLogLog)))"
        );
        // A real column named like a lambda parameter or a struct field is
        // qualified where it is a column, and only there.
        assert_eq!(
            qualify("sum(cardinality(filter(tags, t -> t <> 'x')) + t)", &cols(&["tags", "t"]), &trino, "T0"),
            "sum(cardinality(filter(T0.\"tags\", t -> t <> 'x')) + T0.\"t\")"
        );
        assert_eq!(
            qualify("sum(cast(r as row(a bigint)).a + a)", &cols(&["r", "a"]), &trino, "T0"),
            "sum(cast(T0.\"r\" as row(a bigint)).a + T0.\"a\")"
        );
        let bq = b.get("bigquery").unwrap();
        assert_eq!(qualify("HLL_COUNT.MERGE(users)", &cols(&["users"]), &bq, "T0"), "HLL_COUNT.MERGE(T0.`users`)");
        // Even when a column shares the dotted name's first part.
        assert_eq!(qualify("SAFE.DIVIDE(sum(safe), 2)", &cols(&["safe"]), &bq, "T0"), "SAFE.DIVIDE(sum(T0.`safe`), 2)");
        let pg = b.get("postgres").unwrap();
        assert_eq!(
            qualify("hll_cardinality(hll_union_agg(users::hll))", &cols(&["users", "hll"]), &pg, "T0"),
            "hll_cardinality(hll_union_agg(T0.\"users\"::hll))"
        );
        // A comment is not SQL to qualify.
        assert_eq!(qualify("sum(a) -- a total", &cols(&["a"]), &pg, "T0"), "sum(T0.\"a\") -- a total");
    }

    #[test]
    fn backtick_dialect_treats_double_quotes_as_literals() {
        let d = zsql_dialect::Dialects::builtin().get("mysql").unwrap();
        assert_eq!(column_gsub("`date` || \"date\"", "date", &d, "T0"), "T0.`date` || \"date\"");
    }
}
