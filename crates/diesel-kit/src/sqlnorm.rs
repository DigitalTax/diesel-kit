//! Surface normalization of SQL expressions (see `docs/snapshot.md`, "SQL normalization").
//!
//! A small lexer, not a parser: it makes spelling differences irrelevant (whitespace, comments, keyword case,
//! needless identifier quotes, spacing around punctuation, redundant outer parentheses) and leaves everything else
//! untouched. It never changes what the SQL means.

use crate::pgname;

/// Why an expression could not be normalized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqlSyntaxError(pub(crate) &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Identifier, keyword or parameter (`$1`).
    Word,
    /// Literal (string, number, dollar-quoted): never altered.
    Literal,
    Op,
    Open,
    Close,
    Comma,
    Dot,
    Cast,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
}

const OP_CHARS: &str = "+-*/<>=~!@#%^&|`?:";

fn is_word_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

/// Reads the text after an opening `quote` up to its closing one (doubled quotes are escapes). Returns the raw slice
/// including the delimiters and the index after it.
fn quoted(
    chars: &[char],
    start: usize,
    quote: char,
    backslash: bool,
) -> Result<usize, SqlSyntaxError> {
    let mut i = start + 1;
    while let Some(&c) = chars.get(i) {
        if backslash && c == '\\' {
            i += 2;
        } else if c == quote {
            if chars.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return Ok(i + 1);
            }
        } else {
            i += 1;
        }
    }
    Err(SqlSyntaxError(if quote == '"' {
        "unterminated quoted identifier"
    } else {
        "unterminated string literal"
    }))
}

/// `B'`, `X'`, `N'`, `E'` or `U&'` at `i`: the uppercase prefix and the index of the opening quote.
fn string_prefix(chars: &[char], i: usize) -> Option<(String, usize)> {
    let c = chars.get(i)?.to_ascii_uppercase();
    match (c, chars.get(i + 1), chars.get(i + 2)) {
        ('B' | 'X' | 'N' | 'E', Some('\''), _) => Some((c.to_string(), i + 1)),
        ('U', Some('&'), Some('\'')) => Some(("U&".to_owned(), i + 2)),
        _ => None,
    }
}

fn tag_end(chars: &[char], start: usize) -> Option<usize> {
    // `$tag$` where tag is empty or an identifier without `$`.
    let mut i = start + 1;
    if chars.get(i).is_some_and(|c| is_word_start(*c) && *c != '$') {
        while chars.get(i).is_some_and(|c| is_word_char(*c) && *c != '$') {
            i += 1;
        }
    }
    (chars.get(i) == Some(&'$')).then_some(i + 1)
}

#[allow(clippy::too_many_lines)] // one flat lexer loop reads better than split pieces
fn tokenize(sql: &str) -> Result<Vec<Token>, SqlSyntaxError> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut newline_before = false;
    let push = |out: &mut Vec<Token>, kind, text: String| out.push(Token { kind, text });
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            newline_before |= c == '\n' || c == '\r';
            i += 1;
            continue;
        } else if c == '-' && next == Some('-') {
            while chars.get(i).is_some_and(|c| *c != '\n') {
                i += 1;
            }
            continue;
        } else if c == '/' && next == Some('*') {
            let mut depth = 0_usize;
            loop {
                match (chars.get(i), chars.get(i + 1)) {
                    (Some('/'), Some('*')) => {
                        depth += 1;
                        i += 2;
                    }
                    (Some('*'), Some('/')) => {
                        depth = depth.saturating_sub(1);
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    }
                    (Some(_), _) => i += 1,
                    (None, _) => return Err(SqlSyntaxError("unterminated comment")),
                }
            }
            newline_before = false;
            continue;
        } else if c == '\'' || string_prefix(&chars, i).is_some() {
            let (prefix, quote_at) = match string_prefix(&chars, i) {
                Some(p) => p,
                None => (String::new(), i),
            };
            let end = quoted(&chars, quote_at, '\'', prefix == "E")?;
            let body: String = chars[quote_at..end].iter().collect();
            // Adjacent literals separated by whitespace with a newline are one literal (SQL standard).
            let continues = prefix.is_empty()
                && newline_before
                && out
                    .last()
                    .is_some_and(|t: &Token| t.kind == Kind::Literal && t.text.ends_with('\''));
            if continues && let Some(last) = out.last_mut() {
                last.text.pop();
                last.text.push_str(&body[1..]);
            } else {
                push(&mut out, Kind::Literal, format!("{prefix}{body}"));
            }
            i = end;
        } else if c == '"' {
            let end = quoted(&chars, i, '"', false)?;
            let inner: String = chars[i + 1..end - 1]
                .iter()
                .collect::<String>()
                .replace("\"\"", "\"");
            let text = if inner.is_empty() || pgname::needs_quotes(&inner) {
                chars[i..end].iter().collect()
            } else {
                inner
            };
            push(&mut out, Kind::Word, text);
            i = end;
        } else if c == '$' && next.is_some_and(|n| n.is_ascii_digit()) {
            let mut end = i + 1;
            while chars.get(end).is_some_and(char::is_ascii_digit) {
                end += 1;
            }
            push(&mut out, Kind::Word, chars[i..end].iter().collect());
            i = end;
        } else if c == '$' && tag_end(&chars, i).is_some() {
            let tag_end = tag_end(&chars, i).unwrap_or(i + 1);
            let tag: Vec<char> = chars[i..tag_end].to_vec();
            let mut end = tag_end;
            while end < chars.len() && chars[end..].get(..tag.len()) != Some(&tag[..]) {
                end += 1;
            }
            if end >= chars.len() {
                return Err(SqlSyntaxError("unterminated dollar-quoted string"));
            }
            end += tag.len();
            push(&mut out, Kind::Literal, chars[i..end].iter().collect());
            i = end;
        } else if c.is_ascii_digit() {
            let mut end = i;
            while let Some(&d) = chars.get(end) {
                if d.is_ascii_alphanumeric() || d == '.' || d == '_' {
                    // `1e+5`, `1E-5`
                    let exp =
                        matches!(d, 'e' | 'E') && matches!(chars.get(end + 1), Some('+' | '-'));
                    end += if exp { 2 } else { 1 };
                } else {
                    break;
                }
            }
            let text: String = chars[i..end].iter().collect();
            push(&mut out, Kind::Literal, text.to_ascii_lowercase());
            i = end;
        } else if is_word_start(c) {
            let mut end = i;
            while chars.get(end).is_some_and(|c| is_word_char(*c)) {
                end += 1;
            }
            let text: String = chars[i..end].iter().collect();
            push(&mut out, Kind::Word, text.to_ascii_lowercase());
            i = end;
        } else if c == ':' && next == Some(':') {
            push(&mut out, Kind::Cast, "::".to_owned());
            i += 2;
        } else if OP_CHARS.contains(c) {
            let mut end = i;
            // A comment start ends an operator.
            while chars.get(end).is_some_and(|c| OP_CHARS.contains(*c))
                && !(chars.get(end) == Some(&'-') && chars.get(end + 1) == Some(&'-'))
                && !(chars.get(end) == Some(&'/') && chars.get(end + 1) == Some(&'*'))
                && !(chars.get(end) == Some(&':') && chars.get(end + 1) == Some(&':'))
            {
                end += 1;
            }
            // PostgreSQL: a multi-character operator ends in + or - only if it has one of ~!@#%^&|`? in it,
            // so `=-1` is `=` then `-1`.
            while end - i > 1
                && matches!(chars.get(end - 1), Some('+' | '-'))
                && !chars[i..end - 1].iter().any(|c| "~!@#%^&|`?".contains(*c))
            {
                end -= 1;
            }
            push(&mut out, Kind::Op, chars[i..end].iter().collect());
            i = end;
        } else {
            let (kind, text) = match c {
                '(' | '[' => (Kind::Open, c.to_string()),
                ')' | ']' => (Kind::Close, c.to_string()),
                ',' => (Kind::Comma, ",".to_owned()),
                '.' => (Kind::Dot, ".".to_owned()),
                other => (Kind::Op, other.to_string()),
            };
            push(&mut out, kind, text);
            i += 1;
        }
        newline_before = false;
    }
    Ok(out)
}

/// Index range of the tokens left after removing the redundant outer parentheses, in linear time.
///
/// A pair is redundant when it wraps the whole expression and holds a single expression (no top-level comma, so
/// `(1, 2)` stays a row) that is not empty.
fn strip_outer(tokens: &[Token]) -> (usize, usize) {
    let n = tokens.len();
    let mut matching = vec![None; n];
    let mut has_comma = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            Kind::Open => stack.push(i),
            Kind::Close => {
                if let Some(open) = stack.pop()
                    && let Some(m) = matching.get_mut(open)
                {
                    *m = Some(i);
                }
            }
            Kind::Comma => {
                if let Some(h) = stack.last().and_then(|o| has_comma.get_mut(*o)) {
                    *h = true;
                }
            }
            _ => {}
        }
    }
    let (mut l, mut r) = (0, n);
    while r > l + 2
        && tokens.get(l).is_some_and(|t| t.text == "(")
        && matching.get(l).copied().flatten() == Some(r - 1)
        && !has_comma.get(l).copied().unwrap_or(true)
    {
        l += 1;
        r -= 1;
    }
    (l, r)
}

fn space_between(prev: &Token, cur: &Token) -> bool {
    match (prev.kind, cur.kind) {
        (Kind::Open | Kind::Dot | Kind::Cast, _)
        | (_, Kind::Close | Kind::Comma | Kind::Dot | Kind::Cast)
        | (Kind::Word, Kind::Open) => false,
        (Kind::Close, Kind::Open) if cur.text == "[" => false,
        _ => true,
    }
}

/// Normalizes an SQL expression. Idempotent.
pub(crate) fn normalize(sql: &str) -> Result<String, SqlSyntaxError> {
    let all = tokenize(sql)?;
    let (from, to) = strip_outer(&all);
    Ok(join(all.get(from..to).unwrap_or_default()))
}

fn join(tokens: &[Token]) -> String {
    let mut out = String::new();
    for (i, token) in tokens.iter().enumerate() {
        if let Some(prev) = i.checked_sub(1).and_then(|p| tokens.get(p))
            && space_between(prev, token)
        {
            out.push(' ');
        }
        out.push_str(&token.text);
    }
    out
}

/// `true` when `name` appears as an identifier token (quoting aware). Conservative: qualified and called uses count.
pub(crate) fn mentions(sql: &str, name: &str) -> bool {
    let name = crate::pgname::quote_identifier(name);
    tokenize(sql).is_ok_and(|t| t.iter().any(|t| t.kind == Kind::Word && t.text == name))
}

/// `true` when the expression calls the function `schema.name(`: `name(` counts only in `public` (the search path),
/// `schema.name(` always.
pub(crate) fn calls(sql: &str, schema: &str, name: &str) -> bool {
    let (qs, qn) = (
        crate::pgname::quote_identifier(schema),
        crate::pgname::quote_identifier(name),
    );
    let Ok(t) = tokenize(sql) else { return false };
    t.iter().enumerate().any(|(i, tok)| {
        if tok.kind != Kind::Word
            || tok.text != qn
            || t.get(i + 1).map(|n| n.kind) != Some(Kind::Open)
        {
            return false;
        }
        match i.checked_sub(1).and_then(|p| t.get(p)) {
            Some(d) if d.kind == Kind::Dot => i
                .checked_sub(2)
                .and_then(|p| t.get(p))
                .is_some_and(|q| q.kind == Kind::Word && q.text == qs),
            _ => schema == "public",
        }
    })
}

/// Renames the column `from` to `to` in an expression the way PostgreSQL does when the column is renamed: only bare
/// identifier tokens (quoting aware) that are not qualified, called, cast targets or typed-literal prefixes change.
/// Returns the normalized result, or `None` when the expression cannot be lexed.
pub(crate) fn rename_column(sql: &str, from: &str, to: &str) -> Option<String> {
    let all = tokenize(sql).ok()?;
    let (start, end) = strip_outer(&all);
    let tokens = all.get(start..end)?;
    let (from, to) = (
        crate::pgname::quote_identifier(from),
        crate::pgname::quote_identifier(to),
    );
    let renamed: Vec<Token> = tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let prev = i.checked_sub(1).and_then(|p| tokens.get(p)).map(|p| p.kind);
            let next = tokens.get(i + 1).map(|n| n.kind);
            let bare = t.kind == Kind::Word
                && t.text == from
                && !matches!(prev, Some(Kind::Dot | Kind::Cast))
                && !matches!(next, Some(Kind::Dot | Kind::Open | Kind::Literal));
            if bare {
                Token {
                    kind: Kind::Word,
                    text: to.clone(),
                }
            } else {
                t.clone()
            }
        })
        .collect();
    Some(join(&renamed))
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn spelling_differences_vanish() {
        let a = normalize("((Total_Cents >= 0 AND  \"status\" IN ('a', 'B')))").unwrap_or_default();
        let b = normalize("total_cents>=0 and status in('a','B')").unwrap_or_default();
        assert_eq!(a, "total_cents >= 0 and status in('a', 'B')");
        assert_eq!(a, b);
    }

    #[test]
    fn literals_and_quoted_names_are_kept() {
        assert_eq!(
            normalize("\"Mixed\" = 'It''s'").unwrap_or_default(),
            "\"Mixed\" = 'It''s'"
        );
        assert_eq!(normalize("x::TEXT[]").unwrap_or_default(), "x::text[]");
    }

    #[test]
    fn errors_and_idempotence() {
        assert!(normalize("'open").is_err());
        let once = normalize("(a) + (b)").unwrap_or_default();
        assert_eq!(normalize(&once).unwrap_or_default(), once);
    }
}
