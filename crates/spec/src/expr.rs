//! Formula and SQL expression token parser shared by spec lowering and the
//! planner: bracket references (`[Name]@m`, `[Name]@d`, `[Alias]`), grouping
//! aggregate detection (handling `WITHIN GROUP`, `FILTER`, `OVER`, and
//! parametric calls like ClickHouse's `quantile(0.5)([M])`), and simple
//! measure unwrapping.

use std::collections::HashSet;

// ------------------------------------------------------------------ tokens

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefTag {
    Measure,
    Dimension,
    Untyped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    /// Bare identifier or SQL keyword (stored lower-cased).
    Word(String),
    /// Quoted identifier (`"Col"` or `` `Col` ``), keeping original case.
    QuotedIdent(String),
    /// String literal (`'...'`, or `"..."` when the dialect's identifier quote is not `"`).
    StringLit,
    /// Numeric literal.
    Number,
    /// `[Name]`, `[Name]@m`, or `[Name]@d` (name trimmed, original case preserved).
    BracketRef {
        name: String,
        tag: RefTag,
    },
    LParen,
    RParen,
    Comma,
    Star,
    Op(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

/// The opening and closing identifier quote characters an adapter's quote
/// template (`"@exp"`, `` `@exp` ``, `[@exp]`) wraps around a name. Bracket
/// quoting is 0sql's field-reference syntax, so it falls back to ANSI
/// double quotes.
pub fn quote_pair(template: &str) -> (String, String) {
    let template = if template.is_empty() || template.starts_with('[') { "\"@exp\"" } else { template };
    let (open, close) = template.split_once("@exp").unwrap_or((template, ""));
    let close = if close.is_empty() { open } else { close };
    (open.to_string(), close.to_string())
}

/// String literals: single-quoted always, double-quoted too on a warehouse
/// whose identifier quote is something else (MySQL, BigQuery).
pub fn literal_pattern(open: &str) -> &'static str {
    if open == "\"" {
        r#"'(?:[^']|'')*'"#
    } else {
        r#"'(?:[^']|'')*'|"(?:[^"]|"")*""#
    }
}

/// Tokenizes a SQL expression or calculation formula.
///
/// `quote` is the dialect's identifier quote template (e.g. `"\"@exp\""` or ``"`@exp`"``).
/// Comments (`-- ...` and `/* ... */`) are skipped.
pub fn tokenize(sql: &str, quote: &str) -> Vec<Token> {
    let (open_q, close_q) = quote_pair(quote);
    let ident_open = open_q.as_bytes().first().copied().unwrap_or(b'"');
    let ident_close = close_q.as_bytes().first().copied().unwrap_or(b'"');
    let double_is_string = ident_open != b'"';

    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `-- ...`
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Single-quoted string literal
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(Token { kind: TokenKind::StringLit, start, end: i });
            continue;
        }
        // Double-quoted string literal on dialects whose identifier quote is not `"`
        if double_is_string && b == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(Token { kind: TokenKind::StringLit, start, end: i });
            continue;
        }
        // Quoted identifier (`"..."` or `` `...` ``)
        if b == ident_open {
            let start = i;
            i += 1;
            let mut ident = String::new();
            while i < len {
                if bytes[i] == ident_close {
                    if i + 1 < len && bytes[i + 1] == ident_close {
                        ident.push(ident_close as char);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            out.push(Token { kind: TokenKind::QuotedIdent(ident), start, end: i });
            continue;
        }
        // Bracket reference `[Name]`, `[Name]@m`, `[Name]@d`
        if b == b'[' {
            let start = i;
            if let Some(rel_end) = sql[i + 1..].find(']') {
                let inner_end = i + 1 + rel_end;
                let name = sql[i + 1..inner_end].trim().to_string();
                let mut end = inner_end + 1;
                let mut tag = RefTag::Untyped;
                if end + 1 < len && bytes[end] == b'@' {
                    let next = bytes[end + 1].to_ascii_lowercase();
                    let boundary = end + 2 >= len || !(bytes[end + 2].is_ascii_alphanumeric() || bytes[end + 2] == b'_');
                    if boundary && (next == b'm' || next == b'd') {
                        tag = if next == b'm' { RefTag::Measure } else { RefTag::Dimension };
                        end += 2;
                    }
                }
                out.push(Token { kind: TokenKind::BracketRef { name, tag }, start, end });
                i = end;
                continue;
            }
        }
        // Punctuation
        match b {
            b'(' => {
                out.push(Token { kind: TokenKind::LParen, start: i, end: i + 1 });
                i += 1;
                continue;
            }
            b')' => {
                out.push(Token { kind: TokenKind::RParen, start: i, end: i + 1 });
                i += 1;
                continue;
            }
            b',' => {
                out.push(Token { kind: TokenKind::Comma, start: i, end: i + 1 });
                i += 1;
                continue;
            }
            b'*' => {
                out.push(Token { kind: TokenKind::Star, start: i, end: i + 1 });
                i += 1;
                continue;
            }
            _ => {}
        }
        // Numeric literal (including optional decimal and scientific notation `1e6`, `1.5e-3`)
        if b.is_ascii_digit() {
            let start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < len && matches!(bytes[i], b'e' | b'E') {
                let mut j = i + 1;
                if j < len && matches!(bytes[j], b'+' | b'-') {
                    j += 1;
                }
                if j < len && bytes[j].is_ascii_digit() {
                    i = j;
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            out.push(Token { kind: TokenKind::Number, start, end: i });
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = sql[start..i].to_ascii_lowercase();
            out.push(Token { kind: TokenKind::Word(word), start, end: i });
            continue;
        }
        // Multi-character ASCII operators (compare raw bytes so multi-byte UTF-8 chars never panic)
        if i + 1 < len {
            let two_b = &bytes[i..i + 2];
            if matches!(two_b, b"::" | b"||" | b"!=" | b"<>" | b"<=" | b">=" | b"->") {
                out.push(Token { kind: TokenKind::Op(sql[i..i + 2].to_string()), start: i, end: i + 2 });
                i += 2;
                continue;
            }
        }
        // Single-character operator / punctuation
        let ch = sql[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        out.push(Token { kind: TokenKind::Op(ch.to_string()), start: i, end: next });
        i = next;
    }
    out
}

/// Given the index of an `LParen` token, returns the index of its matching `RParen`.
fn matching_rparen(tokens: &[Token], lparen_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (idx, tok) in tokens.iter().enumerate().skip(lparen_idx) {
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

fn is_word(tok: Option<&Token>, word: &str) -> bool {
    matches!(tok.map(|t| &t.kind), Some(TokenKind::Word(w)) if w == word)
}

fn is_lparen(tok: Option<&Token>) -> bool {
    matches!(tok.map(|t| &t.kind), Some(TokenKind::LParen))
}

fn is_agg(name: &str, aggregates: &[&str]) -> bool {
    aggregates.iter().any(|a| a.eq_ignore_ascii_case(name))
}

// ------------------------------------------------------ column positions

/// Words that continue a type name after `::`: `double precision`,
/// `character varying`, `timestamp with time zone`.
const TYPE_CONTINUATIONS: [&str; 7] = ["precision", "varying", "with", "without", "time", "zone", "unsigned"];

/// Calls whose `AS` is followed by a type rather than an alias.
const CAST_CALLS: [&str; 3] = ["cast", "try_cast", "safe_cast"];

fn is_op(tok: Option<&Token>, op: &str) -> bool {
    matches!(tok.map(|t| &t.kind), Some(TokenKind::Op(o)) if o == op)
}

fn is_name(tok: Option<&Token>) -> bool {
    matches!(tok.map(|t| &t.kind), Some(TokenKind::Word(_) | TokenKind::QuotedIdent(_)))
}

/// The dotted name ending at token `last`: `hll_count.merge`.
fn dotted_name(tokens: &[Token], last: usize) -> String {
    let part = |t: &Token| match &t.kind {
        TokenKind::Word(w) => w.clone(),
        TokenKind::QuotedIdent(q) => q.clone(),
        _ => String::new(),
    };
    let mut parts = vec![part(&tokens[last])];
    let mut i = last;
    while i >= 2 && is_op(tokens.get(i - 1), ".") && is_name(tokens.get(i - 2)) {
        i -= 2;
        parts.push(part(&tokens[i]));
    }
    parts.reverse();
    parts.join(".")
}

/// For each `(`, the index of its `)`; for each `)`, the index of its `(`.
fn paren_pairs(tokens: &[Token]) -> Vec<Option<usize>> {
    let mut pairs = vec![None; tokens.len()];
    let mut stack = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            TokenKind::LParen => stack.push(i),
            TokenKind::RParen => {
                if let Some(open) = stack.pop() {
                    pairs[open] = Some(i);
                    pairs[i] = Some(open);
                }
            }
            _ => {}
        }
    }
    pairs
}

/// Which tokens sit where a name is not a table column, whatever the word:
///
/// - a type: the rest of `cast(x AS …)` (and `try_cast`, `safe_cast`) after
///   its top-level `AS`, and the type term after `::`, so `HyperLogLog`,
///   `STRUCT<a INT64>` and `row(a bigint)` are never columns;
/// - a name right after a `.`: a struct field or the rest of a qualified
///   name, never a column of the table;
/// - a dotted function name: `HLL_COUNT.MERGE(`, `SAFE.DIVIDE(`,
///   `ds.my_fn(`, where no part is a column;
/// - a lambda's parameters and their uses in its body: `t -> t <> 'x'`,
///   `(k, v) -> v > 0`. An arrow followed by a literal is JSON (`data -> 'a'`),
///   not a lambda.
///
/// Rules of position, not lists of names: the list of types and functions a
/// warehouse has is open-ended, and where a name sits is not.
pub fn not_column_positions(tokens: &[Token]) -> Vec<bool> {
    let n = tokens.len();
    let pairs = paren_pairs(tokens);
    let mut out = vec![false; n];

    let mut i = 0;
    while i < n {
        // A dotted chain of names: `a.b.c`. Ends in a call: all function name.
        if is_name(tokens.get(i)) && !is_op(i.checked_sub(1).and_then(|p| tokens.get(p)), ".") && is_op(tokens.get(i + 1), ".") {
            let mut last = i;
            while is_op(tokens.get(last + 1), ".") && is_name(tokens.get(last + 2)) {
                last += 2;
            }
            if is_lparen(tokens.get(last + 1)) {
                for flag in out.iter_mut().take(last + 1).skip(i) {
                    *flag = true;
                }
            }
        }
        // A name after a `.`.
        if is_name(tokens.get(i)) && i > 0 && is_op(tokens.get(i - 1), ".") {
            out[i] = true;
        }
        match &tokens[i].kind {
            // `cast(x AS type)`: everything after the top-level AS.
            TokenKind::Word(w) if CAST_CALLS.contains(&w.as_str()) && is_lparen(tokens.get(i + 1)) => {
                if let Some(close) = pairs[i + 1] {
                    let mut depth = 0i32;
                    let mut j = i + 2;
                    while j < close {
                        match &tokens[j].kind {
                            TokenKind::LParen => depth += 1,
                            TokenKind::RParen => depth -= 1,
                            TokenKind::Word(a) if depth == 0 && a == "as" => {
                                for flag in out.iter_mut().take(close).skip(j + 1) {
                                    *flag = true;
                                }
                                break;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                }
            }
            // `x::type`, `x::varchar(20)`, `x::int[]`, `x::double precision`.
            TokenKind::Op(o) if o == "::" => {
                let mut j = i + 1;
                if is_name(tokens.get(j)) {
                    out[j] = true;
                    j += 1;
                    while matches!(tokens.get(j).map(|t| &t.kind), Some(TokenKind::Word(w)) if TYPE_CONTINUATIONS.contains(&w.as_str())) {
                        out[j] = true;
                        j += 1;
                    }
                    if is_lparen(tokens.get(j)) {
                        if let Some(close) = pairs[j] {
                            for flag in out.iter_mut().take(close + 1).skip(j) {
                                *flag = true;
                            }
                            j = close + 1;
                        }
                    }
                    if is_op(tokens.get(j), "<") {
                        let mut depth = 0i32;
                        while j < n {
                            if is_op(tokens.get(j), "<") {
                                depth += 1;
                            } else if is_op(tokens.get(j), ">") {
                                depth -= 1;
                            }
                            out[j] = true;
                            j += 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                    while matches!(tokens.get(j).map(|t| &t.kind), Some(TokenKind::BracketRef { name, .. }) if name.is_empty()) {
                        out[j] = true;
                        j += 1;
                    }
                }
            }
            // A lambda: `x -> body` or `(x, y) -> body`, as a call's argument.
            TokenKind::Op(o)
                if o == "->" && !matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::StringLit | TokenKind::Number)) =>
            {
                let argument_start = |at: usize| at == 0 || matches!(tokens[at - 1].kind, TokenKind::LParen | TokenKind::Comma);
                let mut params: Vec<(usize, String)> = Vec::new();
                match i.checked_sub(1).map(|p| (p, &tokens[p].kind)) {
                    Some((p, TokenKind::Word(w))) if argument_start(p) => params.push((p, w.clone())),
                    Some((p, TokenKind::RParen)) => {
                        if let Some(open) = pairs[p] {
                            let inner = &tokens[open + 1..p];
                            let simple = !inner.is_empty() && inner.iter().all(|t| matches!(t.kind, TokenKind::Word(_) | TokenKind::Comma));
                            if simple && argument_start(open) {
                                for (k, t) in inner.iter().enumerate() {
                                    if let TokenKind::Word(w) = &t.kind {
                                        params.push((open + 1 + k, w.clone()));
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if !params.is_empty() {
                    for (p, _) in &params {
                        out[*p] = true;
                    }
                    let mut depth = 0i32;
                    let mut j = i + 1;
                    while j < n {
                        match &tokens[j].kind {
                            TokenKind::LParen => depth += 1,
                            TokenKind::RParen if depth == 0 => break,
                            TokenKind::RParen => depth -= 1,
                            TokenKind::Comma if depth == 0 => break,
                            TokenKind::Word(w) if params.iter().any(|(_, name)| name == w) && !is_op(tokens.get(j - 1), ".") => {
                                out[j] = true
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

// ------------------------------------------------------- aggregate analysis

/// One outermost grouping aggregate call inside a formula (excluding window
/// calls `... OVER (...)`, while descending into window arguments so an
/// aggregate inside `lag(max([M]), 1) over (...)` is still discovered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateSpan {
    /// Lower-case aggregate function name (e.g. `"sum"`, `"avg"`, `"percentile_cont"`, `"quantile"`).
    pub func: String,
    /// Full byte span in the input SQL (including parametric args, `WITHIN GROUP`, and `FILTER`).
    pub start: usize,
    pub end: usize,
    /// Byte span of the value argument content (inside the primary/value parens).
    pub args_start: usize,
    pub args_end: usize,
    /// Optional byte span of the `WHERE` condition inside `FILTER (WHERE <cond>)`.
    pub filter_start: Option<usize>,
    pub filter_end: Option<usize>,
    /// Whether the value argument list starts with `DISTINCT`.
    pub distinct: bool,
    /// Lower-cased unique references inside the full call span.
    pub measures: Vec<String>,
    pub dimensions: Vec<String>,
    pub aliases: Vec<String>,
}

/// What one outermost aggregate call reads: the `@m` names, the `@d`
/// names and the untyped references inside its parentheses, lower-cased.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AggregateCall {
    pub measures: Vec<String>,
    pub dimensions: Vec<String>,
    pub aliases: Vec<String>,
}

/// Finds every outermost grouping aggregate call in `sql`, along with whether
/// `sql` contains any window `OVER (...)` clause.
pub fn analyze_aggregates(sql: &str, aggregates: &[&str], quote: &str) -> (Vec<AggregateSpan>, bool) {
    let tokens = tokenize(sql, quote);
    let mut calls = Vec::new();
    let mut windowed = false;
    scan_range(&tokens, 0, tokens.len(), aggregates, &mut calls, &mut windowed);
    (calls, windowed)
}

fn scan_range(tokens: &[Token], from: usize, to: usize, aggregates: &[&str], out: &mut Vec<AggregateSpan>, windowed: &mut bool) {
    let mut i = from;
    while i < to {
        // Detect any `OVER (` window clause, even on non-aggregate window functions like `lag(...) over (...)`.
        // Still descend inside `OVER (...)` so grouping aggregates inside `ORDER BY` / `PARTITION BY` are discovered.
        if is_word(tokens.get(i), "over") && is_lparen(tokens.get(i + 1)) {
            *windowed = true;
            if let Some(rp) = matching_rparen(tokens, i + 1) {
                scan_range(tokens, i + 2, rp, aggregates, out, windowed);
                i = rp + 1;
                continue;
            }
        }
        // Function call `Word LParen`
        if let (TokenKind::Word(fn_name), Some(Token { kind: TokenKind::LParen, .. })) = (&tokens[i].kind, tokens.get(i + 1)) {
            if let Some(rp1) = matching_rparen(tokens, i + 1) {
                if is_agg(fn_name, aggregates) {
                    // Check for ClickHouse parametric call `quantile(0.5)([M])`
                    let mut val_lp = i + 1;
                    let mut val_rp = rp1;
                    let mut cur = rp1 + 1;
                    if cur < to && is_lparen(tokens.get(cur)) {
                        if let Some(rp2) = matching_rparen(tokens, cur) {
                            val_lp = cur;
                            val_rp = rp2;
                            cur = rp2 + 1;
                        }
                    }
                    // Optional `WITHIN GROUP (ORDER BY ...)`
                    let mut within_lp_rp: Option<(usize, usize)> = None;
                    if cur + 2 < to
                        && is_word(tokens.get(cur), "within")
                        && is_word(tokens.get(cur + 1), "group")
                        && is_lparen(tokens.get(cur + 2))
                    {
                        if let Some(wrp) = matching_rparen(tokens, cur + 2) {
                            within_lp_rp = Some((cur + 2, wrp));
                            cur = wrp + 1;
                        }
                    }
                    // Optional `FILTER (WHERE ...)`
                    let mut filter_span: Option<(usize, usize)> = None;
                    let mut filter_tok_range: Option<(usize, usize)> = None;
                    if cur + 2 < to && is_word(tokens.get(cur), "filter") && is_lparen(tokens.get(cur + 1)) {
                        if let Some(frp) = matching_rparen(tokens, cur + 1) {
                            if is_word(tokens.get(cur + 2), "where") && cur + 3 <= frp {
                                let cond_start = if cur + 3 < frp { tokens[cur + 3].start } else { tokens[frp].start };
                                let cond_end = tokens[frp].start;
                                filter_span = Some((cond_start, cond_end));
                                filter_tok_range = Some((cur + 3, frp));
                            }
                            cur = frp + 1;
                        }
                    }
                    // If followed by `OVER (...)`, this call is a WINDOW function, NOT a grouping aggregate!
                    // Descend into its arguments, FILTER clause, and OVER (...) clause in case any of them wrap
                    // a grouping aggregate (e.g. `sum(sum(x)) over (order by avg(y))`).
                    if cur < to && is_word(tokens.get(cur), "over") && is_lparen(tokens.get(cur + 1)) {
                        *windowed = true;
                        scan_range(tokens, val_lp + 1, val_rp, aggregates, out, windowed);
                        if let Some((f_from, f_to)) = filter_tok_range {
                            scan_range(tokens, f_from, f_to, aggregates, out, windowed);
                        }
                        if let Some(orp) = matching_rparen(tokens, cur + 1) {
                            scan_range(tokens, cur + 2, orp, aggregates, out, windowed);
                            i = orp + 1;
                        } else {
                            i = cur + 1;
                        }
                        continue;
                    }

                    // Grouping aggregate call!
                    let distinct = is_word(tokens.get(val_lp + 1), "distinct");
                    let (args_start, args_end) = if let Some((wlp, wrp)) = within_lp_rp {
                        // Extract the expression inside `WITHIN GROUP (ORDER BY <expr>)` when present.
                        let mut a_start = tokens[wlp].end;
                        if is_word(tokens.get(wlp + 1), "order") && is_word(tokens.get(wlp + 2), "by") && wlp + 3 < wrp {
                            a_start = tokens[wlp + 3].start;
                        }
                        (a_start, tokens[wrp].start)
                    } else {
                        (tokens[val_lp].end, tokens[val_rp].start)
                    };

                    let mut measures = Vec::new();
                    let mut dimensions = Vec::new();
                    let mut aliases = Vec::new();
                    for tok in &tokens[i..cur] {
                        if let TokenKind::BracketRef { name, tag } = &tok.kind {
                            let lower = name.to_ascii_lowercase();
                            match tag {
                                RefTag::Measure => push_unique(&mut measures, lower),
                                RefTag::Dimension => push_unique(&mut dimensions, lower),
                                RefTag::Untyped => push_unique(&mut aliases, lower),
                            }
                        }
                    }
                    out.push(AggregateSpan {
                        func: fn_name.clone(),
                        start: tokens[i].start,
                        end: tokens[cur - 1].end,
                        args_start,
                        args_end,
                        filter_start: filter_span.map(|(s, _)| s),
                        filter_end: filter_span.map(|(_, e)| e),
                        distinct,
                        measures,
                        dimensions,
                        aliases,
                    });
                    i = cur;
                    continue;
                }
            }
        }
        i += 1;
    }
}

/// A simple single top-level aggregate measure expression (`sum(e)`, `avg(e)`,
/// `min(e)`, `max(e)`, `count(*)`, `count(e)`, `count(distinct e)`),
/// optionally with `FILTER (WHERE cond)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleAggregate {
    pub func: String,
    pub distinct: bool,
    pub wild: bool,
    /// Trimmed inner SQL expression (or `CASE WHEN cond THEN inner END` if `FILTER` was present).
    pub inner: String,
}

/// If `sql` is a single top-level simple aggregate call (ignoring outer
/// balancing parentheses, with no `OVER`, `WITHIN GROUP`, parametric args, or
/// surrounding arithmetic/wrapper functions), returns its decomposed form.
pub fn unwrap_simple_aggregate(sql: &str, quote: &str) -> Option<SimpleAggregate> {
    const SIMPLE: [&str; 5] = ["sum", "avg", "min", "max", "count"];
    let tokens = tokenize(sql, quote);
    if tokens.is_empty() {
        return None;
    }
    // Strip redundant outer balanced parentheses: `(sum(x))` -> `sum(x)`.
    let mut lo = 0usize;
    let mut hi = tokens.len();
    while hi > lo + 2 && is_lparen(tokens.get(lo)) && matching_rparen(&tokens, lo) == Some(hi - 1) {
        lo += 1;
        hi -= 1;
    }
    let TokenKind::Word(func) = &tokens[lo].kind else { return None };
    if !SIMPLE.contains(&func.as_str()) {
        return None;
    }
    if lo + 1 >= hi || !is_lparen(tokens.get(lo + 1)) {
        return None;
    }
    let rp = matching_rparen(&tokens, lo + 1)?;
    // Reject parametric calls, WITHIN GROUP, OVER, or any trailing tokens other than FILTER (WHERE ...).
    let mut cur = rp + 1;
    let mut filter_cond: Option<&str> = None;
    if cur + 2 < hi && is_word(tokens.get(cur), "filter") && is_lparen(tokens.get(cur + 1)) {
        let frp = matching_rparen(&tokens, cur + 1)?;
        if !is_word(tokens.get(cur + 2), "where") || frp + 1 != hi || cur + 3 >= frp {
            return None;
        }
        let c_start = tokens[cur + 3].start;
        let c_end = tokens[frp].start;
        filter_cond = Some(sql[c_start..c_end].trim());
        cur = frp + 1;
    }
    if cur != hi {
        return None;
    }
    // Empty args like `count()` are invalid; multi-arg calls (top-level comma) are not simple.
    let arg_tokens = &tokens[lo + 2..rp];
    if arg_tokens.is_empty() {
        return None;
    }
    let mut depth = 0i32;
    for t in arg_tokens {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Comma if depth == 0 => return None,
            _ => {}
        }
    }
    let distinct = is_word(arg_tokens.first(), "distinct");
    let has_all = !distinct && is_word(arg_tokens.first(), "all");
    let body_tokens = if distinct || has_all { &arg_tokens[1..] } else { arg_tokens };
    if body_tokens.is_empty() {
        return None;
    }
    let raw_wild = body_tokens.len() == 1 && matches!(body_tokens[0].kind, TokenKind::Star);
    let raw_inner = sql[body_tokens[0].start..body_tokens.last().unwrap().end].trim();
    let (wild, inner) = match filter_cond {
        Some(cond) if raw_wild => (false, format!("(CASE WHEN {cond} THEN 1 END)")),
        Some(cond) => (false, format!("(CASE WHEN {cond} THEN {raw_inner} END)")),
        None => (raw_wild, raw_inner.to_string()),
    };
    Some(SimpleAggregate { func: func.clone(), distinct, wild, inner })
}

// --------------------------------------------------- compatibility helpers

/// True when `sql` contains at least one grouping aggregate call (outside `OVER`).
pub fn has_aggregates(sql: &str, aggregates: &[&str]) -> bool {
    let (calls, _) = analyze_aggregates(sql, aggregates, "\"@exp\"");
    !calls.is_empty()
}

/// Whether the formula aggregates, has no window, and keeps every bracket
/// reference inside an aggregate call: `count(distinct [Customer]@d)` does,
/// `count(distinct [Customer]@d) + [Region]@d` and `sum(x) over (...)` do not.
pub fn aggregates_every_reference(sql: &str, aggregates: &[&str]) -> bool {
    let tokens = tokenize(sql, "\"@exp\"");
    let (calls, windowed) = analyze_aggregates(sql, aggregates, "\"@exp\"");
    if windowed || calls.is_empty() {
        return false;
    }
    for tok in &tokens {
        if matches!(tok.kind, TokenKind::BracketRef { .. }) && !calls.iter().any(|c| tok.start >= c.start && tok.end <= c.end) {
            return false;
        }
    }
    true
}

/// The outermost grouping aggregate calls of a formula, in order, with what
/// each reads.
pub fn aggregate_calls(sql: &str, aggregates: &[&str]) -> Vec<AggregateCall> {
    let (spans, _) = analyze_aggregates(sql, aggregates, "\"@exp\"");
    spans.into_iter().map(|s| AggregateCall { measures: s.measures, dimensions: s.dimensions, aliases: s.aliases }).collect()
}

/// Bracket references in a formula: (`@m` names, `@d` names, untyped aliases),
/// preserving original case.
pub fn parse_refs(sql: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let tokens = tokenize(sql, "\"@exp\"");
    let (mut m, mut d, mut p) = (Vec::new(), Vec::new(), Vec::new());
    for tok in tokens {
        if let TokenKind::BracketRef { name, tag } = tok.kind {
            match tag {
                RefTag::Measure => push_unique(&mut m, name),
                RefTag::Dimension => push_unique(&mut d, name),
                RefTag::Untyped => push_unique(&mut p, name),
            }
        }
    }
    (m, d, p)
}

/// Rails `ExpressionParser.ungroupable?`: aggregates or windows cannot be grouped by.
pub fn ungroupable(sql: &str, aggregates: &[&str]) -> bool {
    let (calls, windowed) = analyze_aggregates(sql, aggregates, "\"@exp\"");
    windowed || !calls.is_empty()
}

// ------------------------------------------------------------ full parser

/// What a field expression or calculation formula reads. Columns are the bare
/// words and quoted identifiers that are neither reserved keywords nor
/// function names; bracket references are `[Name]@m` measures, `[Name]@d`
/// dimensions and untyped `[Alias]` projection references.
#[derive(Debug, Clone, Default)]
pub struct ParsedExpression {
    /// Table columns the expression reads; quoted identifiers keep their
    /// case, bare words are lower-cased.
    pub columns: Vec<String>,
    pub field_refs: Vec<String>,
    pub measure_refs: Vec<String>,
    pub dimension_refs: Vec<String>,
    pub functions: Vec<String>,
    pub windowed: bool,
    /// `count(*)` and friends.
    pub wild: bool,
    /// Outermost grouping aggregate calls (outside `OVER`).
    pub aggregate_spans: Vec<AggregateSpan>,
    aggregates: Vec<String>,
    unaggregated_dims: Vec<String>,
}

impl ParsedExpression {
    /// `reserved` and `aggregates` are the dialect's lists (lower-case);
    /// `quote` is its identifier quote template.
    pub fn parse(expression: &str, reserved: &[String], aggregates: &[String], quote: &str) -> Self {
        let tokens = tokenize(expression, quote);
        let agg_refs: Vec<&str> = aggregates.iter().map(String::as_str).collect();
        let (aggregate_spans, windowed) = analyze_aggregates(expression, &agg_refs, quote);

        let reserved_set: HashSet<&str> = reserved.iter().map(String::as_str).collect();
        let mut out = ParsedExpression { windowed, aggregate_spans, aggregates: aggregates.to_vec(), ..Default::default() };
        let not_column = not_column_positions(&tokens);

        for (i, tok) in tokens.iter().enumerate() {
            // A type, a struct field, a dotted function name or a lambda
            // parameter: read as nothing, neither column nor function.
            if not_column[i] {
                // The last part of a dotted call names the function whole.
                if matches!(tok.kind, TokenKind::Word(_)) && is_lparen(tokens.get(i + 1)) && i > 0 && is_op(tokens.get(i - 1), ".") {
                    out.functions.push(dotted_name(&tokens, i));
                }
                continue;
            }
            match &tok.kind {
                TokenKind::BracketRef { name, tag } => {
                    let lower = name.to_ascii_lowercase();
                    match tag {
                        RefTag::Measure => push_unique(&mut out.measure_refs, lower),
                        RefTag::Dimension => {
                            push_unique(&mut out.dimension_refs, lower.clone());
                            if !out.aggregate_spans.iter().any(|c| tok.start >= c.start && tok.end <= c.end) {
                                push_unique(&mut out.unaggregated_dims, lower);
                            }
                        }
                        RefTag::Untyped => push_unique(&mut out.field_refs, lower),
                    }
                }
                TokenKind::QuotedIdent(ident) => push_unique(&mut out.columns, ident.clone()),
                TokenKind::Word(w) => {
                    if is_lparen(tokens.get(i + 1)) {
                        out.functions.push(w.clone());
                        if matches!(tokens.get(i + 2).map(|t| &t.kind), Some(TokenKind::Star))
                            && matches!(tokens.get(i + 3).map(|t| &t.kind), Some(TokenKind::RParen))
                        {
                            out.wild = true;
                        }
                    } else if !reserved_set.contains(w.as_str()) {
                        push_unique(&mut out.columns, w.clone());
                    }
                }
                _ => {}
            }
        }
        // Remove any bare word that also appeared as a function name in this expression.
        let fn_set: HashSet<&str> = out.functions.iter().map(String::as_str).collect();
        out.columns.retain(|c| !fn_set.contains(c.as_str()));
        out
    }

    /// True when the expression contains at least one grouping aggregate call
    /// (excluding window calls `... OVER (...)`).
    pub fn has_aggregate_functions(&self) -> bool {
        !self.aggregate_spans.is_empty()
    }

    pub fn has_window_functions(&self) -> bool {
        self.windowed
    }

    /// The `@d` references that sit outside every grouping aggregate call:
    /// what SQL demands be grouped when the expression aggregates.
    pub fn unaggregated_dimension_refs(&self) -> Vec<String> {
        self.unaggregated_dims.clone()
    }

    pub fn aggregates(&self) -> &[String] {
        &self.aggregates
    }
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

#[cfg(test)]
mod parser_tests {
    use super::*;

    fn parse(sql: &str) -> ParsedExpression {
        let reserved: Vec<String> = [
            "__str__",
            "as",
            "cast",
            "case",
            "when",
            "then",
            "else",
            "end",
            "and",
            "or",
            "not",
            "null",
            "from",
            "in",
            "is",
            "over",
            "partition",
            "by",
            "order",
            "within",
            "group",
            "filter",
            "where",
            "distinct",
            "day",
            "month",
            "year",
            "date",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let aggregates: Vec<String> =
            ["sum", "count", "avg", "min", "max", "percentile_cont", "quantile"].iter().map(|s| s.to_string()).collect();
        ParsedExpression::parse(sql, &reserved, &aggregates, "\"@exp\"")
    }

    #[test]
    fn aggregates_every_reference_wants_each_reference_under_an_aggregate() {
        let aggs = ["sum", "count", "avg", "min", "max"];
        assert!(aggregates_every_reference("count(distinct [Customer ID]@d)", &aggs));
        assert!(aggregates_every_reference("count(distinct lower([Customer ID]@d)) * 1.0 / max([Region]@d)", &aggs));
        assert!(!aggregates_every_reference("count(distinct [Customer ID]@d) + [Region]@d", &aggs));
        assert!(!aggregates_every_reference("lower([Region]@d)", &aggs));
        assert!(!aggregates_every_reference("sum([Units]@d) over (order by [Date]@d)", &aggs));
        assert!(!aggregates_every_reference("upper('count(') || [Region]@d", &aggs));
        assert!(!aggregates_every_reference("'count(' || [Region]@d", &aggs));
        assert!(aggregates_every_reference("max('sum(' || [Region]@d)", &aggs));
        assert!(aggregate_calls("'sum(' || [Region]@d || ')'", &aggs).is_empty());
    }

    #[test]
    fn aggregate_calls_list_what_each_outermost_call_reads() {
        let aggs = ["sum", "count", "avg", "min", "max"];
        let calls = aggregate_calls("sum([Net Paid]@m) / count(distinct [Customer ID]@d)", &aggs);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].measures.clone(), calls[0].dimensions.clone()), (vec!["net paid".to_string()], vec![]));
        assert_eq!((calls[1].measures.clone(), calls[1].dimensions.clone()), (vec![], vec!["customer id".to_string()]));

        let calls =
            aggregate_calls("count(distinct case when sum([Net Paid]@m) > 1 or [Paid] > 2 then [Customer ID]@d end) + [Region]@d", &aggs);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].measures, vec!["net paid"]);
        assert_eq!(calls[0].dimensions, vec!["customer id"]);
        assert_eq!(calls[0].aliases, vec!["paid"]);
    }

    #[test]
    fn handles_within_group_filter_over_and_parametric_clickhouse_aggregates() {
        // Ordered-set WITHIN GROUP
        let p = parse("percentile_cont(0.5) within group (order by [Net Paid]@m)");
        assert!(p.has_aggregate_functions());
        assert!(!p.has_window_functions());
        assert_eq!(p.aggregate_spans.len(), 1);
        assert_eq!(p.aggregate_spans[0].func, "percentile_cont");
        assert_eq!(p.aggregate_spans[0].measures, vec!["net paid"]);

        // ClickHouse parametric aggregate `quantile(0.5)([Net Paid]@m)`
        let p = parse("quantile(0.5)([Net Paid]@m)");
        assert!(p.has_aggregate_functions());
        assert_eq!(p.aggregate_spans.len(), 1);
        assert_eq!(p.aggregate_spans[0].func, "quantile");
        assert_eq!(p.aggregate_spans[0].measures, vec!["net paid"]);

        // FILTER (WHERE ...)
        let sql = "count(distinct [Customer ID]@d) filter (where [Net Paid]@m > 100)";
        let p = parse(sql);
        assert!(p.has_aggregate_functions());
        assert_eq!(p.aggregate_spans.len(), 1);
        assert_eq!(p.aggregate_spans[0].dimensions, vec!["customer id"]);
        assert_eq!(p.aggregate_spans[0].measures, vec!["net paid"]);
        let f = &sql[p.aggregate_spans[0].filter_start.unwrap()..p.aggregate_spans[0].filter_end.unwrap()];
        assert_eq!(f.trim(), "[Net Paid]@m > 100");

        // Window OVER (...) is NOT a grouping aggregate
        let p = parse("sum([Net Paid]@m) over (order by [Date]@d)");
        assert!(!p.has_aggregate_functions());
        assert!(p.has_window_functions());

        // Grouping aggregate nested INSIDE a window function IS discovered
        let p = parse("lag(max([Net Paid]@m), 7) over (order by [Date]@d)");
        assert!(p.has_aggregate_functions());
        assert!(p.has_window_functions());
        assert_eq!(p.aggregate_spans.len(), 1);
        assert_eq!(p.aggregate_spans[0].func, "max");
    }

    #[test]
    fn unwraps_simple_aggregates_and_refuses_wrapped_ones() {
        assert_eq!(
            unwrap_simple_aggregate("sum(ss_net_paid)", "\"@exp\""),
            Some(SimpleAggregate { func: "sum".into(), distinct: false, wild: false, inner: "ss_net_paid".into() })
        );
        assert_eq!(
            unwrap_simple_aggregate("(avg(price * qty))", "\"@exp\""),
            Some(SimpleAggregate { func: "avg".into(), distinct: false, wild: false, inner: "price * qty".into() })
        );
        assert_eq!(
            unwrap_simple_aggregate("count(distinct customer_sk)", "\"@exp\""),
            Some(SimpleAggregate { func: "count".into(), distinct: true, wild: false, inner: "customer_sk".into() })
        );
        assert_eq!(
            unwrap_simple_aggregate("count(*)", "\"@exp\""),
            Some(SimpleAggregate { func: "count".into(), distinct: false, wild: true, inner: "*".into() })
        );
        assert_eq!(
            unwrap_simple_aggregate("sum(amount) filter (where status = 'paid')", "\"@exp\""),
            Some(SimpleAggregate {
                func: "sum".into(),
                distinct: false,
                wild: false,
                inner: "(CASE WHEN status = 'paid' THEN amount END)".into()
            })
        );
        assert_eq!(
            unwrap_simple_aggregate("count(*) filter (where status = 'paid')", "\"@exp\""),
            Some(SimpleAggregate {
                func: "count".into(),
                distinct: false,
                wild: false,
                inner: "(CASE WHEN status = 'paid' THEN 1 END)".into()
            })
        );
        assert_eq!(
            unwrap_simple_aggregate("sum(all amount)", "\"@exp\""),
            Some(SimpleAggregate { func: "sum".into(), distinct: false, wild: false, inner: "amount".into() })
        );
        // Wrapped or compound expressions must NOT unwrap.
        assert_eq!(unwrap_simple_aggregate("sum(x) / 100", "\"@exp\""), None);
        assert_eq!(unwrap_simple_aggregate("coalesce(sum(x), 0)", "\"@exp\""), None);
        assert_eq!(unwrap_simple_aggregate("sum(a) / nullif(sum(b), 0)", "\"@exp\""), None);
        assert_eq!(unwrap_simple_aggregate("sum(x) over (order by y)", "\"@exp\""), None);
    }

    #[test]
    fn columns_functions_and_references() {
        let p = parse("sum(ss_net_paid) / count(*)");
        assert_eq!(p.columns, vec!["ss_net_paid"]);
        assert_eq!(p.functions, vec!["sum", "count"]);
        assert!(p.has_aggregate_functions());
        assert!(p.wild);

        let p = parse("\"Enrollment (K-12)\" || ' - ' || district");
        assert_eq!(p.columns, vec!["Enrollment (K-12)", "district"]);

        let p = parse("sum([Net Paid]@m) / [Rows] + [Region]@d");
        assert_eq!(p.measure_refs, vec!["net paid"]);
        assert_eq!(p.dimension_refs, vec!["region"]);
        assert_eq!(p.field_refs, vec!["rows"]);
        assert!(p.columns.is_empty());

        let p = parse("date(substr(\"Date\", 1, 4) || '-01')");
        assert_eq!(p.columns, vec!["Date"]);
        assert_eq!(p.functions, vec!["date", "substr"]);
    }

    /// Vendor function-page shapes, one warehouse per group: each names the
    /// table columns it reads and nothing else. Types, struct fields, dotted
    /// function names and lambda parameters are not columns, whatever the word.
    #[test]
    fn types_dotted_calls_and_lambdas_are_not_columns() {
        let cases: &[(&str, &[&str])] = &[
            // Trino, Athena
            ("cardinality(merge(cast(users as HyperLogLog)))", &["users"]),
            ("value_at_quantile(merge(cast(lat AS tdigest)), 0.95)", &["lat"]),
            ("value_at_quantile(merge(cast(lat as qdigest(double))), 0.5)", &["lat"]),
            ("sum(cast(r as row(a bigint, b varchar)).a)", &["r"]),
            ("sum(cardinality(filter(tags, t -> t <> 'x')))", &["tags"]),
            ("sum(reduce(xs, 0, (s, x) -> s + x, s -> s))", &["xs"]),
            ("max(transform(xs, x -> x * rate))", &["xs", "rate"]),
            ("try_cast(v as P4HyperLogLog)", &["v"]),
            // BigQuery
            ("HLL_COUNT.MERGE(users)", &["users"]),
            ("KLL_QUANTILES.MERGE_POINT_FLOAT64(lat, 0.95)", &["lat"]),
            ("SAFE.DIVIDE(sum(a), sum(b))", &["a", "b"]),
            ("sum(cast(x as STRUCT<a INT64, b ARRAY<STRING>>).a)", &["x"]),
            ("safe_cast(v as NUMERIC)", &["v"]),
            ("my_dataset.my_fn(v)", &["v"]),
            // Postgres, Redshift, Snowflake, Databricks
            ("hll_cardinality(hll_union_agg(users::hll))", &["users"]),
            ("sum(v::numeric(10, 2))", &["v"]),
            ("max(v::double precision)", &["v"]),
            ("count(distinct tags::text[])", &["tags"]),
            ("public.hll_union_agg(users)", &["users"]),
            // Druid
            ("APPROX_COUNT_DISTINCT_DS_HLL(users_hll)", &["users_hll"]),
            // ClickHouse: a parametric call is still a call.
            ("quantileTDigestMerge(0.95)(lat)", &["lat"]),
        ];
        for (sql, want) in cases {
            assert_eq!(parse(sql).columns, want.to_vec(), "{sql}");
        }
        assert_eq!(parse("HLL_COUNT.MERGE(users)").functions, vec!["hll_count.merge"]);
    }

    #[test]
    fn what_stays_a_column() {
        // A struct column read by field is the column.
        assert_eq!(parse("sum(payload.amount)").columns, vec!["payload"]);
        // An arrow into JSON is not a lambda.
        assert_eq!(parse("max(data -> 'total')").columns, vec!["data"]);
        assert_eq!(parse("max(data -> 0)").columns, vec!["data"]);
        // An alias-like AS outside a cast does not hide what follows.
        assert_eq!(parse("sum(cast(a as int) + b)").columns, vec!["a", "b"]);
        // A lambda's name is bound only inside its body.
        assert_eq!(parse("sum(cardinality(filter(xs, t -> t > 0)) + t)").columns, vec!["xs", "t"]);
    }

    #[test]
    fn unaggregated_dimension_refs_ignore_those_inside_aggregates() {
        let p = parse("case when [Region]@d is null then null else sum(case when [Category]@d = 'x' then 1 end) end");
        assert_eq!(p.unaggregated_dimension_refs(), vec!["region"]);
        assert!(parse("sum(x) over (partition by y)").has_window_functions());
    }
}
