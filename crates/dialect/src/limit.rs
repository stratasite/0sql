//! A row limit for a statement somebody else wrote.
//!
//! The planner's own statements take their limit through
//! [`Dialect::apply_limit`], which knows where they begin. A modeller's
//! `sample_sql` is any read at all, and may say how many rows it wants
//! already: `LIMIT`, `TOP`, `FETCH FIRST`. [`Dialect::limit_statement`]
//! gives such a statement the limit asked for, in place of its own.
//!
//! It reads the statement as tokens (strings, quoted names, comments
//! and brackets told apart from the words), and looks only at the words
//! outside every bracket: the clauses of the statement itself, never a
//! subquery's. Where it is sure what it sees, it changes the one number
//! or adds the one clause. Where it is not, it does not guess: the
//! statement is wrapped whole as a derived table, and the limit goes on
//! the query around it.

use crate::{Dialect, Error};

/// How a statement was given its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limited {
    /// It had a limit of its own, and its number was changed.
    Replaced,
    /// It had none, and the dialect's clause was added.
    Added,
    /// It could not be read surely enough to change: it is a derived
    /// table now, and the limit is on the query around it. A limit of
    /// its own still holds inside, so the smaller of the two wins; and
    /// where a warehouse does not keep a derived table's order, its
    /// `ORDER BY` no longer orders the rows.
    Wrapped,
    /// It is not a query (`SHOW`, `DESCRIBE`, `PRAGMA`), so no limit can
    /// be written into it: it is as it was.
    Untouched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Number,
    Quoted,
    Open,
    Close,
    Comma,
    Semicolon,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: Kind,
    from: usize,
    to: usize,
    /// How many brackets it is inside. A bracket itself is outside the
    /// group it opens or closes.
    depth: u32,
}

/// How a dialect's text is read where dialects differ.
#[derive(Debug, Clone, Copy)]
struct Reading {
    /// `[name]` is a quoted name (SQL Server); elsewhere `[` opens an
    /// array.
    square_names: bool,
    /// `#` begins a comment (MySQL, BigQuery); elsewhere it is an
    /// operator.
    hash_comments: bool,
}

/// The statement as tokens, or `None` when it cannot be read surely: a
/// string or comment that never ends, brackets that do not pair, a
/// dollar-quoted string, or a backslash before a quote, which ends the
/// string in one dialect and not in the next.
fn tokens(sql: &str, reading: Reading) -> Option<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0u32;
    let mut at = 0;
    while at < bytes.len() {
        let c = bytes[at];
        let next = bytes.get(at + 1).copied();
        match c {
            _ if c.is_ascii_whitespace() => at += 1,
            b'-' if next == Some(b'-') => at = line_end(bytes, at),
            b'#' if reading.hash_comments => at = line_end(bytes, at),
            b'/' if next == Some(b'*') => {
                let close = sql[at + 2..].find("*/")?;
                at += 2 + close + 2;
            }
            b'\'' | b'"' | b'`' => {
                let to = quoted(bytes, at, c)?;
                out.push(Token { kind: Kind::Quoted, from: at, to, depth });
                at = to;
            }
            b'[' if reading.square_names => {
                let to = quoted(bytes, at, b']')?;
                out.push(Token { kind: Kind::Quoted, from: at, to, depth });
                at = to;
            }
            b'$' if next.is_some_and(|n| n == b'$' || n.is_ascii_alphabetic() || n == b'_') => return None,
            b'(' | b'[' | b'{' => {
                out.push(Token { kind: if c == b'(' { Kind::Open } else { Kind::Other }, from: at, to: at + 1, depth });
                depth += 1;
                at += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                out.push(Token { kind: if c == b')' { Kind::Close } else { Kind::Other }, from: at, to: at + 1, depth });
                at += 1;
            }
            b',' | b';' => {
                out.push(Token { kind: if c == b',' { Kind::Comma } else { Kind::Semicolon }, from: at, to: at + 1, depth });
                at += 1;
            }
            _ if c.is_ascii_digit() => {
                let mut to = at;
                while to < bytes.len() && (bytes[to].is_ascii_alphanumeric() || bytes[to] == b'.' || bytes[to] == b'_') {
                    to += 1;
                }
                out.push(Token { kind: Kind::Number, from: at, to, depth });
                at = to;
            }
            _ if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                let mut to = at;
                while to < bytes.len() && (bytes[to].is_ascii_alphanumeric() || matches!(bytes[to], b'_' | b'$') || bytes[to] >= 0x80) {
                    to += 1;
                }
                out.push(Token { kind: Kind::Word, from: at, to, depth });
                at = to;
            }
            _ => {
                out.push(Token { kind: Kind::Other, from: at, to: at + 1, depth });
                at += 1;
            }
        }
    }
    (depth == 0).then_some(out)
}

/// Past the end of the line `at` is on.
fn line_end(bytes: &[u8], at: usize) -> usize {
    bytes[at..].iter().position(|b| *b == b'\n').map_or(bytes.len(), |n| at + n + 1)
}

/// Past the end of the quoted text that opens at `at` and closes with
/// `close`, doubled to say itself.
fn quoted(bytes: &[u8], at: usize, close: u8) -> Option<usize> {
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(|n| matches!(n, b'\'' | b'"' | b'`' | b'\\')) {
            return None;
        }
        if bytes[i] == close {
            if bytes.get(i + 1) == Some(&close) {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// A statement read: its tokens outside every bracket, and its text.
struct Read<'a> {
    sql: &'a str,
    all: &'a [Token],
    /// Indexes into `all` of the tokens outside every bracket.
    top: Vec<usize>,
}

impl Read<'_> {
    fn token(&self, i: usize) -> Option<&Token> {
        self.top.get(i).map(|at| &self.all[*at])
    }

    fn text(&self, i: usize) -> &str {
        self.token(i).map_or("", |t| &self.sql[t.from..t.to])
    }

    fn is(&self, i: usize, kind: Kind) -> bool {
        self.token(i).is_some_and(|t| t.kind == kind)
    }

    fn word(&self, i: usize, words: &[&str]) -> bool {
        self.is(i, Kind::Word) && words.iter().any(|w| self.text(i).eq_ignore_ascii_case(w))
    }

    /// A count of rows written as digits and nothing else.
    fn count(&self, i: usize) -> bool {
        self.is(i, Kind::Number) && self.text(i).bytes().all(|b| b.is_ascii_digit())
    }

    fn len(&self) -> usize {
        self.top.len()
    }

    /// The last place a word of `words` stands.
    fn last(&self, words: &[&str]) -> Option<usize> {
        (0..self.len()).rev().find(|i| self.word(*i, words))
    }

    fn any(&self, from: usize, words: &[&str]) -> bool {
        (from..self.len()).any(|i| self.word(i, words))
    }

    /// The statement with the token at `i` written as `with`.
    fn swapped(&self, i: usize, with: &str, end: usize) -> String {
        let t = self.token(i).copied().unwrap_or(Token { kind: Kind::Other, from: end, to: end, depth: 0 });
        format!("{}{with}{}", &self.sql[..t.from], &self.sql[t.to..end])
    }
}

const SET_OPERATIONS: [&str; 4] = ["UNION", "INTERSECT", "EXCEPT", "MINUS"];

/// Words that begin a clause after which a `LIMIT` cannot simply be
/// written: locking, an engine's own settings, an output format.
const AFTER_A_LIMIT: [&str; 6] = ["FOR", "SETTINGS", "FORMAT", "OPTION", "INTO", "LOCK"];

impl Dialect {
    /// `sql` limited to `n` rows, whatever limit it had: the statement,
    /// and how it was limited.
    ///
    /// A `LIMIT n` (with an `OFFSET`, or MySQL's `LIMIT m, n`), a
    /// `FETCH FIRST n ROWS ONLY` or a `TOP n` on the statement itself
    /// has its number changed. A query with none gets this dialect's
    /// clause. Anything else that is a query (a limit that is not a
    /// plain number, `TOP … PERCENT` or `WITH TIES`, set operations with
    /// no limit after them, a clause that must stay last) is wrapped,
    /// its common table expressions left in front. What is not a query
    /// is returned as it was.
    pub fn limit_statement(&self, sql: &str, n: u64) -> Result<(String, Limited), Error> {
        let style = self.str("limit_style")?;
        if !matches!(style, "suffix" | "top") {
            return Err(Error::LimitStyle(self.name.clone(), style.to_string()));
        }
        let tops = style == "top";
        let reading = Reading { square_names: tops, hash_comments: matches!(self.name.as_str(), "mysql" | "bigquery") };
        let n = n.to_string();
        let Some(mut all) = tokens(sql, reading) else {
            // Not read: wrapped as text, less the semicolon it may end with.
            let inner = sql.trim().trim_end_matches(';').trim_end();
            return Ok((self.wrapped("", inner, &n)?, Limited::Wrapped));
        };
        while all.last().is_some_and(|t| t.kind == Kind::Semicolon) {
            all.pop();
        }
        // Nothing, or two statements: not this function's to mend.
        let (Some(first), Some(last)) = (all.first().copied(), all.last().copied()) else {
            return Ok((sql.to_string(), Limited::Untouched));
        };
        if all.iter().any(|t| t.kind == Kind::Semicolon) {
            return Ok((sql.to_string(), Limited::Untouched));
        }
        let end = last.to;
        let read = Read { sql, all: &all, top: (0..all.len()).filter(|i| all[*i].depth == 0).collect() };
        if first.kind == Kind::Open {
            return Ok((self.wrapped("", &sql[first.from..end], &n)?, Limited::Wrapped));
        }
        if !read.word(0, &["SELECT", "WITH"]) {
            return Ok((sql.to_string(), Limited::Untouched));
        }
        // Where the query itself begins: past the common table
        // expressions, each of which is in brackets.
        let Some(select) = (0..read.len()).find(|i| read.word(*i, &["SELECT"])) else { return Ok((sql.to_string(), Limited::Untouched)) };
        let main = read.token(select).map_or(0, |t| t.from);
        let wrap = || Ok((self.wrapped(&sql[..main], &sql[main..end], &n)?, Limited::Wrapped));
        let sets = read.any(select, &SET_OPERATIONS);

        // FETCH FIRST n ROWS ONLY.
        let fetch = (0..read.len()).rev().find(|i| read.word(*i, &["FETCH"]) && read.word(i + 1, &["FIRST", "NEXT"]));
        // LIMIT n, which ClickHouse's LIMIT n BY is not.
        let limit = read.last(&["LIMIT"]).filter(|i| !read.word(i + 2, &["BY"]));
        // TOP n, straight after SELECT and what may stand between.
        let after_select = select + 1 + usize::from(read.word(select + 1, &["DISTINCT", "ALL"]));
        let top_number = |i: usize| -> Option<(usize, usize)> {
            // The tokens TOP's count takes: `n`, or `(n)`.
            if read.count(i) {
                return Some((i, i));
            }
            let open = *read.top.get(i)?;
            let inside = read.is(i, Kind::Open) && read.is(i + 1, Kind::Close) && read.top[i + 1] == open + 2;
            (inside && all[open + 1].kind == Kind::Number && sql[all[open + 1].from..all[open + 1].to].bytes().all(|b| b.is_ascii_digit()))
                .then_some((i, i + 1))
        };
        // Where TOP is no reserved word, it is one only when a count follows.
        let top = read.word(after_select, &["TOP"]).then_some(after_select).filter(|i| tops || top_number(i + 1).is_some());

        match (fetch, limit, top) {
            (Some(i), None, None) => {
                let whole = read.count(i + 2) && read.word(i + 3, &["ROW", "ROWS"]) && read.word(i + 4, &["ONLY"]) && read.len() == i + 5;
                if whole {
                    Ok((read.swapped(i + 2, &n, end), Limited::Replaced))
                } else {
                    wrap()
                }
            }
            (None, Some(i), None) => {
                let rest = read.len() - (i + 1).min(read.len());
                // Which token is the count, when what follows LIMIT is
                // a shape this knows.
                let offset =
                    read.word(i + 2, &["OFFSET"]) && read.count(i + 3) && (rest == 3 || rest == 4 && read.word(i + 4, &["ROW", "ROWS"]));
                let count = if read.count(i + 1) && (rest == 1 || offset) {
                    Some(i + 1)
                } else if read.count(i + 1) && read.is(i + 2, Kind::Comma) && read.count(i + 3) && rest == 3 {
                    // MySQL's `LIMIT offset, count`.
                    Some(i + 3)
                } else {
                    None
                };
                match count {
                    Some(count) => Ok((read.swapped(count, &n, end), Limited::Replaced)),
                    None => wrap(),
                }
            }
            (None, None, Some(i)) => {
                // TOP limits the SELECT it is in: with a set operation
                // that is one branch, not the statement.
                let Some((_, to)) = top_number(i + 1).filter(|_| !sets) else { return wrap() };
                if read.word(to + 1, &["PERCENT", "WITH"]) {
                    return wrap();
                }
                let (Some(top), Some(last)) = (read.token(i), read.token(to)) else { return wrap() };
                let clause = if tops { self.render("limit_clause", &[("n", &n)])? } else { format!("TOP {n}") };
                Ok((format!("{}{clause}{}", &sql[..top.from], &sql[last.to..end]), Limited::Replaced))
            }
            (None, None, None) => {
                if sets {
                    return wrap();
                }
                if tops {
                    // TOP and OFFSET do not go together: an OFFSET that
                    // ends the statement takes a FETCH after it.
                    if let Some(offset) = read.last(&["OFFSET"]) {
                        let ends = read.count(offset + 1) && read.word(offset + 2, &["ROW", "ROWS"]) && read.len() == offset + 3;
                        return if ends { Ok((format!("{} FETCH NEXT {n} ROWS ONLY", &sql[..end]), Limited::Added)) } else { wrap() };
                    }
                    let Some(after) = read.token(after_select - 1) else { return wrap() };
                    let clause = self.render("limit_clause", &[("n", &n)])?;
                    return Ok((format!("{} {clause}{}", &sql[..after.to], &sql[after.to..end]), Limited::Added));
                }
                // A clause that must stay last. `OPTION` takes brackets;
                // the others, followed by one, are a function's name.
                let last_clause = |i: usize| {
                    if read.word(i, &["OPTION"]) {
                        read.is(i + 1, Kind::Open)
                    } else {
                        read.word(i, &AFTER_A_LIMIT) && !read.is(i + 1, Kind::Open)
                    }
                };
                if (select..read.len()).any(last_clause) {
                    return wrap();
                }
                Ok((self.apply_limit(&sql[..end], main, &n)?, Limited::Added))
            }
            // Two limits at once: whichever holds is not for this to say.
            _ => wrap(),
        }
    }

    /// `inner` as a derived table under this dialect's limit, with
    /// `before` (its common table expressions) left in front. The line
    /// breaks keep a comment that ends `inner` from taking the bracket
    /// with it.
    fn wrapped(&self, before: &str, inner: &str, n: &str) -> Result<String, Error> {
        self.apply_limit(&format!("{before}SELECT * FROM (\n{inner}\n) AS zsql_sample"), before.len(), n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Dialects;

    fn limited(dialect: &str, sql: &str) -> (String, Limited) {
        Dialects::builtin().get(dialect).unwrap().limit_statement(sql, 7).unwrap_or_else(|e| panic!("{dialect}: {e}"))
    }

    /// Every dialect that writes its limit as a clause at the end.
    fn suffixed() -> Vec<String> {
        let all = Dialects::builtin();
        all.names().unwrap().into_iter().filter(|n| all.get(n).unwrap().str("limit_style").unwrap() == "suffix").collect()
    }

    #[test]
    fn a_statement_with_no_limit_gets_the_dialects_own() {
        for name in suffixed() {
            assert_eq!(
                limited(&name, "SELECT status, count(*) FROM orders GROUP BY 1 ORDER BY 2 DESC"),
                ("SELECT status, count(*) FROM orders GROUP BY 1 ORDER BY 2 DESC\nLIMIT 7".to_string(), Limited::Added),
                "{name}"
            );
        }
        assert_eq!(
            limited("sqlserver", "SELECT status, count(*) FROM orders GROUP BY status"),
            ("SELECT TOP (7) status, count(*) FROM orders GROUP BY status".to_string(), Limited::Added)
        );
        assert_eq!(limited("sqlserver", "select distinct status from orders").0, "select distinct TOP (7) status from orders");
        // The semicolon and what follows it are not part of the statement.
        assert_eq!(limited("postgres", "SELECT a FROM t ;  -- done\n").0, "SELECT a FROM t\nLIMIT 7");
        // A comment that ends the statement does not take the limit with it.
        assert_eq!(limited("postgres", "SELECT a FROM t -- all of them").0, "SELECT a FROM t\nLIMIT 7");
        // Past the common table expressions, whose own limits are theirs.
        assert_eq!(
            limited("postgres", "WITH top AS (SELECT a FROM t LIMIT 5) SELECT a FROM top"),
            ("WITH top AS (SELECT a FROM t LIMIT 5) SELECT a FROM top\nLIMIT 7".to_string(), Limited::Added)
        );
        assert_eq!(
            limited("sqlserver", "WITH c AS (SELECT TOP 5 a FROM t) SELECT a FROM c").0,
            "WITH c AS (SELECT TOP 5 a FROM t) SELECT TOP (7) a FROM c"
        );
    }

    #[test]
    fn a_limit_of_its_own_is_replaced_larger_or_smaller() {
        for name in suffixed() {
            for theirs in ["3", "50000"] {
                assert_eq!(
                    limited(&name, &format!("SELECT a FROM t ORDER BY a LIMIT {theirs}")),
                    ("SELECT a FROM t ORDER BY a LIMIT 7".to_string(), Limited::Replaced),
                    "{name}"
                );
            }
        }
        assert_eq!(limited("postgres", "select a from t limit 100 offset 20;").0, "select a from t limit 7 offset 20");
        assert_eq!(limited("postgres", "SELECT a FROM t OFFSET 20 LIMIT 100").0, "SELECT a FROM t OFFSET 20 LIMIT 7");
        assert_eq!(limited("mysql", "SELECT a FROM t LIMIT 20, 100").0, "SELECT a FROM t LIMIT 20, 7");
        assert_eq!(
            limited("trino", "SELECT a FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 100 ROWS ONLY"),
            ("SELECT a FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 7 ROWS ONLY".to_string(), Limited::Replaced)
        );
        assert_eq!(limited("snowflake", "SELECT a FROM t FETCH FIRST 100 ROWS ONLY").0, "SELECT a FROM t FETCH FIRST 7 ROWS ONLY");
        assert_eq!(limited("sqlserver", "SELECT TOP 100 a FROM t"), ("SELECT TOP (7) a FROM t".to_string(), Limited::Replaced));
        assert_eq!(limited("sqlserver", "SELECT DISTINCT TOP (100) a FROM t").0, "SELECT DISTINCT TOP (7) a FROM t");
        assert_eq!(
            limited("sqlserver", "SELECT a FROM t ORDER BY a OFFSET 0 ROWS FETCH NEXT 100 ROWS ONLY").0,
            "SELECT a FROM t ORDER BY a OFFSET 0 ROWS FETCH NEXT 7 ROWS ONLY"
        );
        assert_eq!(
            limited("sqlserver", "SELECT a FROM t ORDER BY a OFFSET 5 ROWS").0,
            "SELECT a FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 7 ROWS ONLY"
        );
        // Where TOP is a word a warehouse takes without reserving it.
        assert_eq!(limited("redshift", "SELECT TOP 100 a FROM t"), ("SELECT TOP 7 a FROM t".to_string(), Limited::Replaced));
        assert_eq!(limited("postgres", "SELECT top, a FROM t").0, "SELECT top, a FROM t\nLIMIT 7", "a column called top is a column");
        // After a set operation a LIMIT is the whole statement's.
        assert_eq!(
            limited("postgres", "SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 LIMIT 100").0,
            "SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 LIMIT 7"
        );
    }

    #[test]
    fn only_the_statements_own_limit_is_read() {
        // In a subquery, a string, a quoted name and a comment: none is it.
        let sql = "SELECT a, 'limit 5' AS \"limit 9\" /* LIMIT 4 */ FROM (SELECT a FROM t LIMIT 3) s -- limit 2";
        assert_eq!(limited("postgres", sql), (format!("{}\nLIMIT 7", sql.trim_end_matches(" -- limit 2")), Limited::Added));
        assert_eq!(
            limited("sqlserver", "SELECT [top], a FROM (SELECT TOP 3 a, [top] FROM t) s").0,
            "SELECT TOP (7) [top], a FROM (SELECT TOP 3 a, [top] FROM t) s"
        );
        assert_eq!(limited("mysql", "SELECT a FROM t # limit 3").0, "SELECT a FROM t\nLIMIT 7");
        assert_eq!(
            limited("bigquery", "SELECT `limit` FROM t WHERE a IN UNNEST([1, 2])").0,
            "SELECT `limit` FROM t WHERE a IN UNNEST([1, 2])\nLIMIT 7"
        );
        // A function called what a closing clause is called is a function.
        assert_eq!(limited("clickhouse", "SELECT format('{}', a) FROM t").1, Limited::Added);
        // ClickHouse's LIMIT n BY is another clause.
        assert_eq!(
            limited("clickhouse", "SELECT a, b FROM t ORDER BY a LIMIT 1 BY a"),
            ("SELECT a, b FROM t ORDER BY a LIMIT 1 BY a\nLIMIT 7".to_string(), Limited::Added)
        );
        assert_eq!(limited("clickhouse", "SELECT a, b FROM t LIMIT 1 BY a LIMIT 100").0, "SELECT a, b FROM t LIMIT 1 BY a LIMIT 7");
    }

    #[test]
    fn what_cannot_be_read_surely_is_wrapped() {
        let wrapped = |dialect: &str, sql: &str| {
            let (made, how) = limited(dialect, sql);
            assert_eq!(how, Limited::Wrapped, "{dialect}: {sql}\n{made}");
            made
        };
        assert_eq!(
            wrapped("postgres", "SELECT a FROM t LIMIT ALL"),
            "SELECT * FROM (\nSELECT a FROM t LIMIT ALL\n) AS zsql_sample\nLIMIT 7"
        );
        assert_eq!(
            wrapped("sqlserver", "SELECT TOP 10 PERCENT a FROM t"),
            "SELECT TOP (7) * FROM (\nSELECT TOP 10 PERCENT a FROM t\n) AS zsql_sample"
        );
        wrapped("sqlserver", "SELECT TOP (5) WITH TIES a FROM t ORDER BY a");
        wrapped("sqlserver", "SELECT TOP (@n) a FROM t");
        wrapped("postgres", "SELECT a FROM t LIMIT 5 + 5");
        wrapped("postgres", "SELECT a FROM t FETCH FIRST 5 ROWS WITH TIES");
        wrapped("postgres", "SELECT a FROM t FETCH FIRST ROW ONLY");
        wrapped("postgres", "SELECT a FROM t UNION ALL SELECT a FROM u");
        wrapped("sqlserver", "SELECT TOP 5 a FROM t UNION ALL SELECT a FROM u");
        wrapped("clickhouse", "SELECT a FROM t SETTINGS max_threads = 1");
        wrapped("postgres", "(SELECT a FROM t) UNION (SELECT a FROM u)");
        // The common table expressions stay in front of the query wrapped.
        assert_eq!(
            wrapped("sqlserver", "WITH c AS (SELECT a FROM t) SELECT a FROM c UNION ALL SELECT a FROM c;"),
            "WITH c AS (SELECT a FROM t) SELECT TOP (7) * FROM (\nSELECT a FROM c UNION ALL SELECT a FROM c\n) AS zsql_sample"
        );
        // Text a dialect may end a string in differently, and a string
        // that is not closed.
        assert_eq!(
            wrapped("mysql", "SELECT 'it\\'s' FROM t LIMIT 3;"),
            "SELECT * FROM (\nSELECT 'it\\'s' FROM t LIMIT 3\n) AS zsql_sample\nLIMIT 7"
        );
        wrapped("postgres", "SELECT $$ limit 3 $$ FROM t");
        wrapped("postgres", "SELECT 'open FROM t");
        wrapped("postgres", "SELECT a FROM t)");
    }

    #[test]
    fn what_is_not_a_query_is_left_as_it_was() {
        for sql in ["SHOW TABLES", "DESCRIBE t", "PRAGMA table_info(t)", "DELETE FROM t", "", "SELECT 1; SELECT 2"] {
            assert_eq!(limited("duckdb", sql), (sql.to_string(), Limited::Untouched), "{sql}");
        }
    }
}
