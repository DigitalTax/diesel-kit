//! Dangerous-migration lint: flags statements that lock a table or lose data in production, using
//! [`squawk_linter`] rules, and matches them against explicit acknowledgements written in the SQL.
//!
//! It works on SQL text, so generated and hand-edited migrations are covered alike. Rules and the acknowledgement
//! syntax are specified in `docs/lint.md`.
//!
//! ```
//! use diesel_kit::lint::lint_sql;
//!
//! let report = lint_sql("ALTER TABLE users DROP COLUMN email;")?;
//! assert_eq!(report.unacknowledged[0].rule, "ban-drop-column");
//!
//! let report = lint_sql("-- diesel-kit: allow ban-drop-column -- unused since 2.3\nALTER TABLE users DROP COLUMN email;")?;
//! assert!(report.unacknowledged.is_empty() && report.acknowledged.len() == 1);
//! # Ok::<(), diesel_kit::lint::LintError>(())
//! ```

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use squawk_lexer::{LiteralKind, TokenKind, tokenize};
use squawk_linter::{Linter, LinterSettings, Rule};
use squawk_syntax::SourceFile;

/// Rule id for a statement squawk cannot parse: it cannot be checked, so it needs an acknowledgement too.
pub const UNPARSABLE: &str = "unparsable-statement";

/// The rule ids diesel-kit enforces and `allow` comments may name: squawk rule names (squawk 2.40.1) plus
/// [`UNPARSABLE`].
pub const RULES: [&str; 10] = [
    "adding-required-field",
    "adding-not-nullable-field",
    "ban-drop-column",
    "ban-drop-table",
    "changing-column-type",
    "adding-field-with-default",
    "require-concurrent-index-creation",
    "constraint-missing-not-valid",
    "adding-foreign-key-constraint",
    UNPARSABLE,
];

/// The squawk rules behind [`RULES`].
const SQUAWK_RULES: [Rule; 9] = [
    Rule::AddingRequiredField,
    Rule::AddingNotNullableField,
    Rule::BanDropColumn,
    Rule::BanDropTable,
    Rule::ChangingColumnType,
    Rule::AddingFieldWithDefault,
    Rule::RequireConcurrentIndexCreation,
    Rule::ConstraintMissingNotValid,
    Rule::AddingForeignKeyConstraint,
];

/// Most nested parentheses or brackets a statement may have before it is reported as [`UNPARSABLE`] instead of parsed.
pub const MAX_NESTING: usize = 100;

/// Most tokens a statement may have before it is reported as [`UNPARSABLE`] instead of parsed.
pub const MAX_STATEMENT_TOKENS: usize = 100_000;

const PREFIX: &str = "diesel-kit";

/// Stack of the thread that runs squawk's recursive parser.
const PARSER_STACK: usize = 512 * 1024 * 1024;

/// Rules that do not apply to a table created earlier in the same migration (it has no rows yet).
const NEW_TABLE_EXEMPT: [&str; 5] = [
    "require-concurrent-index-creation",
    "constraint-missing-not-valid",
    "adding-foreign-key-constraint",
    "adding-field-with-default",
    "adding-required-field",
];

/// One dangerous statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Rule id (a squawk rule name, see [`RULES`]).
    pub rule: String,
    /// What is dangerous about it.
    pub message: String,
    /// How to make it safe, when squawk says.
    pub help: Option<String>,
    /// 1-based line where the statement starts.
    pub line: usize,
}

/// A finding with its acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledged {
    /// The finding.
    pub finding: Finding,
    /// The reason written in the `allow` comment.
    pub reason: String,
}

/// The result of linting one migration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Findings without a valid `allow` comment: `generate` warns about them and `check` fails.
    pub unacknowledged: Vec<Finding>,
    /// Findings with an `allow` comment and a reason.
    pub acknowledged: Vec<Acknowledged>,
}

/// Why a migration could not be linted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LintError {
    /// An `allow` comment names a rule diesel-kit does not enforce.
    UnknownRule {
        /// 1-based line of the comment.
        line: usize,
        /// The id as written.
        rule: String,
    },
    /// A `-- diesel-kit:` comment that is not `allow <rule-id> -- <reason>`.
    BadComment {
        /// 1-based line of the comment.
        line: usize,
    },
    /// A file or folder could not be read, or the linter thread failed.
    Io(String),
    /// [`lint_migrations`]: the error of one migration, with its file.
    InFile {
        /// The `migration.sql` that failed.
        file: PathBuf,
        /// What was wrong with it.
        error: Box<LintError>,
    },
}

impl fmt::Display for LintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRule { line, rule } => write!(
                f,
                "line {line}: `{rule}` is not a diesel-kit lint rule (known: {})",
                RULES.join(", ")
            ),
            Self::BadComment { line } => write!(
                f,
                "line {line}: expected `-- diesel-kit: allow <rule-id> -- <reason>`"
            ),
            Self::Io(m) => write!(f, "I/O error: {m}"),
            Self::InFile { file, error } => write!(f, "{}: {error}", file.display()),
        }
    }
}

impl std::error::Error for LintError {}

/// One token with its place in the text.
struct Tok<'a> {
    kind: TokenKind,
    start: usize,
    text: &'a str,
}

impl Tok<'_> {
    fn trivia(&self) -> bool {
        matches!(
            self.kind,
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment { .. }
        )
    }
}

/// One statement: the span of its non-trivia tokens (up to and including the `;`).
struct Stmt {
    first: usize,
    start: usize,
    end: usize,
    too_big: bool,
    created: Option<Vec<String>>,
    target: Option<Vec<String>>,
}

/// A name part: unquoted identifiers fold to lower case, quoted ones keep their text.
fn ident(t: &Tok<'_>) -> Option<String> {
    match t.kind {
        TokenKind::Ident => Some(t.text.to_ascii_lowercase()),
        TokenKind::QuotedIdent { terminated: true } => {
            Some(t.text[1..t.text.len() - 1].replace("\"\"", "\""))
        }
        _ => None,
    }
}

/// `a`, `a.b` or `a.b.c` at `k` in `toks` (non-trivia tokens); the name and the next position.
fn name_at(toks: &[&Tok<'_>], mut k: usize) -> Option<(Vec<String>, usize)> {
    let mut name = vec![ident(toks.get(k)?)?];
    k += 1;
    while toks.get(k).is_some_and(|t| t.kind == TokenKind::Dot) {
        name.push(ident(toks.get(k + 1)?)?);
        k += 2;
    }
    Some((name, k))
}

/// Skips the words of `seq` (lower case) when `toks[k..]` starts with them.
fn skip_words(toks: &[&Tok<'_>], k: usize, seq: &[&str]) -> Option<usize> {
    for (i, w) in seq.iter().enumerate() {
        let t = toks.get(k + i)?;
        if t.kind != TokenKind::Ident || !t.text.eq_ignore_ascii_case(w) {
            return None;
        }
    }
    Some(k + seq.len())
}

fn word_is(toks: &[&Tok<'_>], k: usize, w: &str) -> bool {
    skip_words(toks, k, &[w]).is_some()
}

/// `(table created, table acted on)` of a `CREATE TABLE`, `CREATE INDEX` or `ALTER TABLE` statement.
fn table_names(toks: &[&Tok<'_>]) -> (Option<Vec<String>>, Option<Vec<String>>) {
    if word_is(toks, 0, "create") {
        let mut k = 1;
        while ["temp", "temporary", "unlogged", "global", "local"]
            .iter()
            .any(|w| word_is(toks, k, w))
        {
            k += 1;
        }
        if let Some(mut k) = skip_words(toks, k, &["table"]) {
            k = skip_words(toks, k, &["if", "not", "exists"]).unwrap_or(k);
            return (name_at(toks, k).map(|(n, _)| n), None);
        }
        if word_is(toks, 1, "unique") {
            k = 2;
        }
        if let Some(mut k) = skip_words(toks, k, &["index"]) {
            k = skip_words(toks, k, &["concurrently"]).unwrap_or(k);
            k = skip_words(toks, k, &["if", "not", "exists"]).unwrap_or(k);
            if !word_is(toks, k, "on") {
                k = name_at(toks, k).map_or(k, |(_, n)| n);
            }
            if let Some(mut k) = skip_words(toks, k, &["on"]) {
                k = skip_words(toks, k, &["only"]).unwrap_or(k);
                return (None, name_at(toks, k).map(|(n, _)| n));
            }
        }
    } else if let Some(mut k) = skip_words(toks, 0, &["alter", "table"]) {
        k = skip_words(toks, k, &["if", "exists"]).unwrap_or(k);
        k = skip_words(toks, k, &["only"]).unwrap_or(k);
        return (None, name_at(toks, k).map(|(n, _)| n));
    }
    (None, None)
}

/// Splits the tokens into statements at top-level `;` (strings, dollar quotes, quoted names and comments are single
/// tokens, so a `;` inside them never splits).
fn statements(toks: &[Tok<'_>]) -> Vec<Stmt> {
    let mut out = Vec::new();
    let mut open: Option<usize> = None;
    let close = |first: usize, last: usize, out: &mut Vec<Stmt>| {
        let body: Vec<&Tok<'_>> = toks[first..=last].iter().filter(|t| !t.trivia()).collect();
        if body.len() == 1 && body[0].kind == TokenKind::Semi {
            return; // an empty statement
        }
        let mut depth = 0usize;
        let mut too_big = body.len() > MAX_STATEMENT_TOKENS;
        for t in &body {
            match t.kind {
                TokenKind::OpenParen | TokenKind::OpenBracket => {
                    depth += 1;
                    too_big |= depth > MAX_NESTING;
                }
                TokenKind::CloseParen | TokenKind::CloseBracket => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let (created, target) = table_names(&body);
        let end = toks[last].start + toks[last].text.len();
        out.push(Stmt {
            first,
            start: toks[first].start,
            end,
            too_big,
            created,
            target,
        });
    };
    for (i, t) in toks.iter().enumerate() {
        if t.trivia() {
            continue;
        }
        let first = *open.get_or_insert(i);
        if t.kind == TokenKind::Semi {
            close(first, i, &mut out);
            open = None;
        }
    }
    if let Some(first) = open {
        let last = toks.iter().rposition(|t| !t.trivia()).unwrap_or(first);
        close(first, last, &mut out);
    }
    out
}

/// A violation as squawk reports it, detached from squawk's types.
struct Raw {
    rule: String,
    message: String,
    help: Option<String>,
    at: usize,
}

/// Runs squawk on `text` in a thread with a big stack: its parser is recursive.
type SquawkOutput = (Vec<Raw>, Vec<(String, usize)>);

fn run_squawk(text: String) -> Result<SquawkOutput, LintError> {
    let work = move || {
        let parse = SourceFile::parse(&text);
        let mut linter = Linter::from(SQUAWK_RULES.into_iter().collect::<HashSet<_>>());
        // not "in a transaction": squawk would then exempt tables by their last name part only; `lint_sql` does it
        linter.settings = LinterSettings {
            assume_in_transaction: false,
            ..LinterSettings::default()
        };
        let raws = linter
            .lint(&parse, &text)
            .into_iter()
            .map(|v| Raw {
                rule: v.code.to_string(),
                message: v.message,
                help: v.help,
                at: usize::try_from(u32::from(v.text_range.start())).unwrap_or(usize::MAX),
            })
            .collect();
        let errors = parse
            .errors()
            .iter()
            .map(|e| {
                (
                    e.to_string(),
                    usize::try_from(u32::from(e.range().start())).unwrap_or(usize::MAX),
                )
            })
            .collect();
        (raws, errors)
    };
    let handle = std::thread::Builder::new()
        .name("diesel-kit-lint".into())
        .stack_size(PARSER_STACK)
        .spawn(work)
        .map_err(|e| LintError::Io(format!("cannot start the linter thread: {e}")))?;
    handle
        .join()
        .map_err(|_| LintError::Io("the SQL parser panicked".into()))
}

/// `(rule id, reason)` of a line comment (`-- ...`); `None` when it is not a `diesel-kit:` directive.
///
/// `-- diesel-kit: no-transaction` is a valid directive only where `first` is true (the first non-blank line of the
/// migration); it acknowledges nothing, so it returns `None`.
fn parse_allow(
    comment: &str,
    line: usize,
    first: bool,
) -> Result<Option<(&'static str, String)>, LintError> {
    let body = comment.strip_prefix("--").unwrap_or(comment).trim_start();
    let Some((name, rest)) = body.split_at_checked(PREFIX.len()) else {
        return Ok(None);
    };
    if !name.eq_ignore_ascii_case(PREFIX) {
        return Ok(None);
    }
    let rest = rest.trim_start();
    let bad = LintError::BadComment { line };
    let rest = match rest.strip_prefix(':') {
        Some(after) => after.trim_start(),
        // `-- diesel-kit allow ..`: the colon was forgotten; any other text after the name is just a comment
        None if rest
            .split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("allow")) =>
        {
            return Err(bad);
        }
        None => return Ok(None),
    };
    if rest.trim_end().eq_ignore_ascii_case(NO_TRANSACTION) {
        return if first { Ok(None) } else { Err(bad) };
    }
    let Some((word, rest)) = rest.split_at_checked(5) else {
        return Err(bad);
    };
    if !word.eq_ignore_ascii_case("allow") || !rest.starts_with(char::is_whitespace) {
        return Err(bad);
    }
    let (id, reason) = rest.split_once("--").unwrap_or((rest, ""));
    let id = id.trim();
    if id.is_empty() || id.contains(char::is_whitespace) {
        return Err(bad);
    }
    let rule = RULES
        .into_iter()
        .find(|r| *r == id)
        .ok_or_else(|| LintError::UnknownRule {
            line,
            rule: id.to_owned(),
        })?;
    Ok(Some((rule, reason.trim().to_owned())))
}

/// The directive that opts a migration out of its transaction (see `docs/migrate.md`).
const NO_TRANSACTION: &str = "no-transaction";

/// Strips a leading BOM and turns a lone `\r` into `\n` (same length, so offsets stay valid): `\r`, `\n` and `\r\n` all
/// end a line, as in PostgreSQL.
fn normalize(sql: &str) -> String {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(if c == '\r' && chars.peek() != Some(&'\n') {
            '\n'
        } else {
            c
        });
    }
    out
}

/// Tokens of `sql` (offsets into it). The lexer ends an `E'..'` string at `\'`; PostgreSQL does not, so those are
/// re-scanned here and lexing resumes after the real end.
fn lex(sql: &str) -> Vec<Tok<'_>> {
    let mut toks = Vec::new();
    let mut at = 0;
    'resume: loop {
        for t in tokenize(&sql[at..]) {
            let end = at + t.len as usize;
            if let TokenKind::Literal {
                kind: LiteralKind::EscStr { .. },
            } = t.kind
            {
                let (terminated, real) = real_end(&sql[at..]);
                if real != end - at {
                    toks.push(Tok {
                        kind: TokenKind::Literal {
                            kind: LiteralKind::EscStr { terminated },
                        },
                        start: at,
                        text: &sql[at..at + real],
                    });
                    at += real;
                    continue 'resume;
                }
            }
            toks.push(Tok {
                kind: t.kind,
                start: at,
                text: &sql[at..end],
            });
            at = end;
        }
        return toks;
    }
}

/// `(terminated, end offset)` of the `E'..'` string starting at the beginning of `s`.
fn real_end(s: &str) -> (bool, usize) {
    let b = s.as_bytes();
    let mut i = 2; // `E'`
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'\'' if b.get(i + 1) == Some(&b'\'') => i += 2,
            b'\'' => return (true, i + 1),
            _ => i += 1,
        }
    }
    (false, s.len())
}

/// The directive in one `--` comment.
fn is_no_transaction(comment: &str) -> bool {
    comment
        .strip_prefix("--")
        .and_then(|b| b.trim_start().split_once(':'))
        .is_some_and(|(n, r)| {
            n.trim_end().eq_ignore_ascii_case(PREFIX)
                && r.trim().eq_ignore_ascii_case(NO_TRANSACTION)
        })
}

/// Whether the first thing in `sql` (after blanks and a BOM) is the `-- diesel-kit: no-transaction` directive.
pub(crate) fn has_no_transaction(sql: &str) -> bool {
    let norm = normalize(sql);
    lex(&norm)
        .iter()
        .find(|t| t.kind != TokenKind::Whitespace)
        .is_some_and(|t| t.kind == TokenKind::LineComment && is_no_transaction(t.text.trim_end()))
}

/// The statements of `sql` (without a BOM), split at top-level `;` with the lexer: strings (also `E'..\'..'`),
/// dollar quotes, quoted names and comments never split.
pub(crate) fn split_statements(sql: &str) -> Vec<String> {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let norm = normalize(sql);
    statements(&lex(&norm))
        .iter()
        .map(|s| sql[s.start..s.end].to_owned())
        .collect()
}

/// The 1-based line and the statement of the first transaction-control statement in `sql` (`BEGIN`, `START
/// TRANSACTION`, `COMMIT`, `END`, `ROLLBACK`, `ABORT`, `PREPARE TRANSACTION`, `COMMIT/ROLLBACK PREPARED`;
/// `SAVEPOINT`, `RELEASE` and `ROLLBACK TO` are not).
pub(crate) fn transaction_control(sql: &str) -> Option<(usize, String)> {
    let norm = normalize(sql);
    let toks = lex(&norm);
    for s in statements(&toks) {
        let words: Vec<String> = toks[s.first..]
            .iter()
            .filter(|t| !t.trivia() && t.kind == TokenKind::Ident)
            .take(3)
            .map(|t| t.text.to_ascii_lowercase())
            .collect();
        // the statement's own first token must be that first word (not a quoted name or a literal)
        if toks[s.first].kind != TokenKind::Ident {
            continue;
        }
        let w = |i: usize| words.get(i).map_or("", String::as_str);
        let control = match w(0) {
            "begin" | "commit" | "end" | "abort" => true,
            "start" | "prepare" => w(1) == "transaction",
            "rollback" => {
                let k = usize::from(matches!(w(1), "work" | "transaction")) + 1;
                w(k) != "to"
            }
            _ => false,
        };
        if control {
            let line = norm[..s.start].matches('\n').count() + 1;
            return Some((line, norm[s.start..s.end].to_owned()));
        }
    }
    None
}

/// Lints the SQL of one migration.
///
/// The SQL is assumed to run in a transaction, so a table created earlier in the same migration is not an existing
/// table. A leading byte-order mark is ignored; `\r`, `\n` and `\r\n` all end a line (and a `--` comment), as in
/// PostgreSQL.
///
/// # Errors
/// A malformed `allow` comment (unknown rule id, wrong shape), or a failure to start the parser thread. A missing
/// reason is not an error: the finding stays unacknowledged, with the message saying so.
#[allow(
    clippy::too_many_lines,
    reason = "one pass: comments, squawk, unparsable statements"
)]
pub fn lint_sql(sql: &str) -> Result<Report, LintError> {
    // Same-length rewrites, so every offset stays valid: a lone `\r` becomes `\n`, and squawk's own `squawk-ignore`
    // comments are defused so that only `diesel-kit: allow` acknowledges.
    let norm = normalize(sql).replace("squawk-ignore", "squawk_ignore");
    let toks = lex(&norm);
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(norm.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |offset: usize| line_starts.partition_point(|&s| s <= offset) - 1;

    // real `--` comments only: the lexer knows strings, dollar quotes and block comments
    let mut allows: BTreeMap<usize, (&str, String)> = BTreeMap::new();
    let first_tok = toks.iter().position(|t| t.kind != TokenKind::Whitespace);
    for (i, t) in toks.iter().enumerate() {
        if t.kind == TokenKind::LineComment
            && let Some(a) = parse_allow(t.text, line_of(t.start) + 1, first_tok == Some(i))?
        {
            allows.insert(i, a);
        }
    }
    let stmts = statements(&toks);

    // what squawk sees: statements over the limits are blanked out (and reported below)
    let mut text = norm.clone();
    for s in stmts.iter().filter(|s| s.too_big) {
        let mut spaces = String::new();
        for c in norm[s.start..s.end].chars() {
            for _ in 0..c.len_utf8() {
                spaces.push(if c == '\n' { '\n' } else { ' ' });
            }
        }
        text.replace_range(s.start..s.end, &spaces);
    }
    let (violations, errors) = run_squawk(text)?;

    // an allow comment sits in the unbroken run of comments right above the statement, each on its own line
    let allow_for = |s: &Stmt, rule: &str| -> Option<String> {
        for j in (0..s.first).rev() {
            let t = &toks[j];
            match t.kind {
                TokenKind::Whitespace if t.text.matches('\n').count() >= 2 => return None,
                TokenKind::Whitespace => {}
                TokenKind::LineComment => {
                    let alone = j == 0
                        || (toks[j - 1].kind == TokenKind::Whitespace
                            && (j == 1 || toks[j - 1].text.contains('\n')));
                    if alone
                        && let Some((r, reason)) = allows.get(&j)
                        && *r == rule
                    {
                        return Some(reason.clone());
                    }
                }
                _ => return None,
            }
        }
        None
    };
    let stmt_at = |offset: usize| stmts.partition_point(|s| s.start <= offset).checked_sub(1);

    let mut report = Report::default();
    let mut push =
        |rule: &str, message: String, help: Option<String>, stmt: Option<usize>, offset: usize| {
            let (line, reason) = match stmt {
                Some(i) => (line_of(stmts[i].start), allow_for(&stmts[i], rule)),
                None => (line_of(offset.min(norm.len())), None),
            };
            let mut finding = Finding {
                rule: rule.to_owned(),
                message,
                help,
                line: line + 1,
            };
            match reason {
                Some(reason) if !reason.is_empty() => {
                    report.acknowledged.push(Acknowledged { finding, reason });
                }
                Some(_) => {
                    finding
                        .message
                        .push_str(" (the `allow` comment has no reason after `--`)");
                    report.unacknowledged.push(finding);
                }
                None => report.unacknowledged.push(finding),
            }
        };
    let mut violations = violations;
    // squawk does not see `NOT NULL DEFAULT NULL` as a missing default (PostgreSQL does: it fails on any row)
    for (i, s) in stmts.iter().enumerate() {
        let words: Vec<String> = toks[s.first..]
            .iter()
            .take_while(|t| t.start < s.end)
            .filter(|t| !t.trivia())
            .map(|t| t.text.to_ascii_lowercase())
            .collect();
        let has = |seq: &[&str]| {
            words
                .windows(seq.len())
                .any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
        };
        if s.target.is_some()
            && words.first().is_some_and(|w| w == "alter")
            && has(&["add"])
            && has(&["not", "null"])
            && has(&["default", "null"])
            && !violations
                .iter()
                .any(|v| v.rule == "adding-required-field" && stmt_at(v.at) == Some(i))
        {
            violations.push(Raw {
                rule: "adding-required-field".into(),
                message: "Adding a column that is `NOT NULL` with `DEFAULT NULL` has no default: it fails on any existing row.".into(),
                help: Some("Add a non-null default, or add the column nullable and backfill it.".into()),
                at: s.start,
            });
        }
    }
    for v in violations {
        let stmt = stmt_at(v.at);
        if NEW_TABLE_EXEMPT.contains(&v.rule.as_str())
            && let Some(i) = stmt
            && let Some(target) = &stmts[i].target
            && stmts[..i]
                .iter()
                .any(|s| s.created.as_ref() == Some(target))
        {
            continue;
        }
        push(&v.rule, v.message, v.help, stmt, v.at);
    }
    let help = || {
        Some(
            "Acknowledge it with `-- diesel-kit: allow unparsable-statement -- <reason>`."
                .to_owned(),
        )
    };
    let mut seen = HashSet::new();
    for s in stmts.iter().enumerate().filter(|(_, s)| s.too_big) {
        seen.insert(s.0);
        push(
            UNPARSABLE,
            format!(
                "the statement has more than {MAX_NESTING} nested brackets or {MAX_STATEMENT_TOKENS} tokens, so it was not checked"
            ),
            help(),
            Some(s.0),
            s.1.start,
        );
    }
    for (message, at) in errors {
        let stmt = stmt_at(at);
        if stmt.is_none_or(|i| seen.insert(i)) {
            push(
                UNPARSABLE,
                format!("squawk cannot parse this statement, so it was not checked: {message}"),
                help(),
                stmt,
                at,
            );
        }
    }
    Ok(report)
}

/// The report of one migration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// The `migration.sql` that was linted.
    pub file: PathBuf,
    /// Its findings.
    pub report: Report,
}

/// Lints every `<dir>/<NNNN>_<name>/migration.sql` (other entries are skipped), in numeric folder order. This is
/// what `check` calls: it fails when any report has `unacknowledged` findings.
///
/// # Errors
/// An unreadable folder or file, or a migration with a malformed `allow` comment ([`LintError::InFile`] names it).
pub fn lint_migrations(dir: impl AsRef<Path>) -> Result<Vec<MigrationReport>, LintError> {
    let io = |p: &Path, e: &std::io::Error| LintError::Io(format!("{}: {e}", p.display()));
    list_migrations(dir.as_ref(), false)?
        .into_iter()
        .map(|(_, file)| {
            let sql = std::fs::read_to_string(&file).map_err(|e| io(&file, &e))?;
            match lint_sql(&sql) {
                Ok(report) => Ok(MigrationReport { file, report }),
                Err(error) => Err(LintError::InFile {
                    file,
                    error: Box::new(error),
                }),
            }
        })
        .collect()
}

/// `(folder name, migration.sql)` of every `<dir>/<NNNN>_<name>/migration.sql`, in numeric folder order.
pub(crate) fn list_migrations(
    dir: &Path,
    require_file: bool,
) -> Result<Vec<(String, PathBuf)>, LintError> {
    let io = |p: &Path, e: &std::io::Error| LintError::Io(format!("{}: {e}", p.display()));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| io(dir, &e))? {
        let entry = entry.map_err(|e| io(dir, &e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((number, rest)) = name.split_once('_') else {
            continue;
        };
        if number.is_empty() || rest.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("migration.sql");
        if require_file && !path.is_file() && entry.path().is_dir() {
            return Err(LintError::Io(format!(
                "{name}: migration.sql is missing or not a regular file"
            )));
        }
        if path.is_file() {
            // numeric order without a parse that could overflow: fewer digits (after leading zeros) come first
            let digits = number.trim_start_matches('0').to_owned();
            files.push(((digits.len(), digits, name), path));
        }
    }
    files.sort();
    Ok(files
        .into_iter()
        .map(|((_, _, name), file)| (name, file))
        .collect())
}
