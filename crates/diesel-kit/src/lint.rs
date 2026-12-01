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

use squawk_linter::{Linter, LinterSettings, Rule};
use squawk_syntax::SourceFile;
use squawk_syntax::ast::AstNode;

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

/// Prefix of an acknowledgement comment, after the `--`.
const ALLOW_PREFIX: &str = "diesel-kit:";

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
    /// A file or folder could not be read.
    Io(String),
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
        }
    }
}

impl std::error::Error for LintError {}

/// `(rule id, reason)` of an `allow` comment line; `None` when the line is not a `diesel-kit:` comment.
fn parse_allow(line: &str, number: usize) -> Result<Option<(&'static str, String)>, LintError> {
    let Some(body) = line.trim_start().strip_prefix("--") else {
        return Ok(None);
    };
    let Some(rest) = body.trim_start().strip_prefix(ALLOW_PREFIX) else {
        return Ok(None);
    };
    let bad = LintError::BadComment { line: number };
    let rest = rest.trim_start().strip_prefix("allow").ok_or(bad.clone())?;
    if !rest.starts_with(char::is_whitespace) {
        return Err(bad);
    }
    let (id, reason) = rest.split_once("--").unwrap_or((rest, ""));
    let id = id.trim();
    let rule = RULES.into_iter().find(|r| *r == id).ok_or_else(|| {
        if id.is_empty() || id.contains(char::is_whitespace) {
            bad
        } else {
            LintError::UnknownRule {
                line: number,
                rule: id.to_owned(),
            }
        }
    })?;
    Ok(Some((rule, reason.trim().to_owned())))
}

/// Lints the SQL of one migration.
///
/// The SQL is assumed to run in a transaction, so a table created in the same migration is not an existing table.
///
/// # Errors
/// A malformed `allow` comment (unknown rule id, wrong shape). A missing reason is not
/// an error: the finding stays unacknowledged, with the message saying so.
#[allow(
    clippy::too_many_lines,
    reason = "one pass: allow comments, squawk, unparsable statements"
)]
pub fn lint_sql(sql: &str) -> Result<Report, LintError> {
    let mut allows: BTreeMap<usize, (&str, String)> = BTreeMap::new();
    for (i, line) in sql.lines().enumerate() {
        if let Some(allow) = parse_allow(line, i + 1)? {
            allows.insert(i, allow);
        }
    }
    // squawk's own `squawk-ignore` comments must not acknowledge anything: same-length text, so offsets hold
    let masked = sql.replace("squawk-ignore", "squawk_ignore");
    let parse = SourceFile::parse(&masked);
    let mut linter = Linter::from(SQUAWK_RULES.into_iter().collect::<HashSet<_>>());
    linter.settings = LinterSettings {
        assume_in_transaction: true,
        ..LinterSettings::default()
    };
    let violations = linter.lint(&parse, &masked);
    let tree = parse.tree();
    let starts: Vec<usize> = tree
        .stmts()
        .map(|s| {
            let node = s.syntax();
            let start = node
                .children_with_tokens()
                .find(|x| !x.kind().is_trivia())
                .map_or_else(|| node.text_range().start(), |x| x.text_range().start());
            usize::try_from(u32::from(start)).unwrap_or(usize::MAX)
        })
        .collect();
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |offset: usize| line_starts.partition_point(|&s| s <= offset) - 1;
    let sql_lines: Vec<&str> = sql.lines().collect();

    let mut report = Report::default();
    let mut push = |rule: &str, message: String, help: Option<String>, line: usize| {
        let mut finding = Finding {
            rule: rule.to_owned(),
            message,
            help,
            line: line + 1,
        };
        // the unbroken run of `--` lines right above the statement
        let mut reason = None;
        for l in (0..line).rev() {
            if !sql_lines
                .get(l)
                .is_some_and(|t| t.trim_start().starts_with("--"))
            {
                break;
            }
            if let Some((r, text)) = allows.get(&l)
                && *r == rule
            {
                reason = Some(text.clone());
                break;
            }
        }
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
    for v in violations {
        let at = usize::try_from(u32::from(v.text_range.start())).unwrap_or(usize::MAX);
        // the statement holding the violation: the last one starting at or before it
        let stmt_start = starts
            .iter()
            .copied()
            .take_while(|&s| s <= at)
            .last()
            .unwrap_or(at);
        push(&v.code.to_string(), v.message, v.help, line_of(stmt_start));
    }
    // one finding per statement squawk cannot parse (shortcut: the statement start is the first line after a line
    // ending in `;`, a blank line or a comment)
    let mut seen = HashSet::new();
    for e in parse.errors() {
        let at = usize::try_from(u32::from(e.range().start())).unwrap_or(usize::MAX);
        let mut line = line_of(at.min(sql.len()));
        while line > 0
            && sql_lines.get(line - 1).is_some_and(|t| {
                let t = t.trim();
                !t.is_empty() && !t.starts_with("--") && !t.ends_with(';')
            })
        {
            line -= 1;
        }
        if seen.insert(line) {
            push(
                UNPARSABLE,
                format!("squawk cannot parse this statement, so it was not checked: {e}"),
                Some(
                    "Acknowledge it with `-- diesel-kit: allow unparsable-statement -- <reason>`."
                        .to_owned(),
                ),
                line,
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

/// Lints every `<dir>/<NNNN>_<name>/migration.sql`, in folder order. This is what `check` calls: it fails when any
/// report has `unacknowledged` findings.
///
/// # Errors
/// An unreadable folder or file, or a migration with a malformed `allow` comment.
pub fn lint_migrations(dir: impl AsRef<Path>) -> Result<Vec<MigrationReport>, LintError> {
    let dir = dir.as_ref();
    let io = |p: &Path, e: &std::io::Error| LintError::Io(format!("{}: {e}", p.display()));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| io(dir, &e))? {
        let path = entry.map_err(|e| io(dir, &e))?.path().join("migration.sql");
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files
        .into_iter()
        .map(|file| {
            let sql = std::fs::read_to_string(&file).map_err(|e| io(&file, &e))?;
            let report = lint_sql(&sql)?;
            Ok(MigrationReport { file, report })
        })
        .collect()
}
