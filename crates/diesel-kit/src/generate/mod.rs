//! `generate`: diffs the schema in Rust against the last snapshot and produces the PostgreSQL migration.
//!
//! Three layers, from pure to thin:
//!
//! 1. [`diff`]: old [`Model`] + new [`Model`] -> an ordered `Vec<Change>` (pure, deterministic, offline).
//! 2. [`render`]: `Vec<Change>` -> SQL text (one `;`-terminated statement per block, blank line between blocks, no
//!    `--> statement-breakpoint` markers: the runner executes the file as one script).
//! 3. [`plan`] / [`generate`]: snapshot chaining and the `migrations/<NNNN>_<slug>/{migration.sql,snapshot.json}` files.
//!
//! Ordering, rename and layout rules are specified in `docs/generate.md`.
//!
//! ```
//! use diesel_kit::{generate, schema};
//!
//! let new = schema! { table users { id: uuid().primary_key(), email: text().not_null() } };
//! let migration = generate::plan(None, &new, None)?.expect("changes");
//! assert!(migration.sql.starts_with("CREATE TABLE \"public\".\"users\""));
//! # Ok::<(), generate::GenerateError>(())
//! ```

mod diff;
mod files;
mod render;

use std::fmt;

use crate::lint;
use crate::model::{
    Check, Column, DefaultValue, Enum, ForeignKey, IdentityKind, Index, Model, ObjectName,
    PrimaryKey, Sequence, SqlObject, SqlType, Table, Unique,
};
use crate::snapshot::{Snapshot, SnapshotError};
use crate::validate::ValidationError;

pub use diff::diff;
pub use files::{
    Generated, LatestSnapshot, MIGRATION_FILE_NAME, generate, latest_snapshot, write_migration,
};

/// One schema change. [`diff`] returns them in the order they must run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// `CREATE SCHEMA`.
    CreateSchema(String),
    /// `DROP SCHEMA` (only after everything in it is gone).
    DropSchema(String),
    /// `CREATE TYPE .. AS ENUM`.
    CreateEnum(Enum),
    /// `ALTER TYPE .. ADD VALUE` with `BEFORE`/`AFTER` (both `None` only when the enum had no labels).
    AddEnumValue {
        /// The enum.
        name: ObjectName,
        /// The new label.
        value: String,
        /// Insert before this label.
        before: Option<String>,
        /// Insert after this label.
        after: Option<String>,
    },
    /// Labels removed or reordered: the old type is renamed `<name>__dk_old`, the new one is created, and every column
    /// using it gets an [`Change::AlterColumnType`] with `USING col::text::new`; the old type is dropped at the end.
    RecreateEnum(Enum),
    /// `DROP TYPE`.
    DropEnum(ObjectName),
    /// `ALTER TYPE .. RENAME TO` and/or `SET SCHEMA`.
    RenameEnum {
        /// Current name.
        from: ObjectName,
        /// New name.
        to: ObjectName,
    },
    /// `CREATE SEQUENCE`.
    CreateSequence(Sequence),
    /// `ALTER SEQUENCE` with every option spelled out (unset ones go back to PostgreSQL's defaults).
    AlterSequence(Sequence),
    /// `ALTER SEQUENCE .. RENAME TO` and/or `SET SCHEMA`.
    RenameSequence {
        /// Current name.
        from: ObjectName,
        /// New name.
        to: ObjectName,
    },
    /// `DROP SEQUENCE`.
    DropSequence(ObjectName),
    /// `CREATE TABLE` with its columns, primary key, unique constraints and checks (indexes and foreign keys are
    /// separate changes).
    CreateTable(Table),
    /// `DROP TABLE`.
    DropTable(ObjectName),
    /// `ALTER TABLE .. RENAME TO` and/or `SET SCHEMA`.
    RenameTable {
        /// Current name.
        from: ObjectName,
        /// New name.
        to: ObjectName,
    },
    /// `ENABLE`/`DISABLE ROW LEVEL SECURITY`.
    SetRowLevelSecurity {
        /// The table.
        table: ObjectName,
        /// The new state.
        enabled: bool,
    },
    /// `ADD COLUMN`.
    AddColumn {
        /// The table.
        table: ObjectName,
        /// The column.
        column: Column,
    },
    /// `DROP COLUMN`.
    DropColumn {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `RENAME COLUMN`.
    RenameColumn {
        /// The table (already under its new name).
        table: ObjectName,
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },
    /// `ALTER COLUMN .. SET DATA TYPE`, with `USING` when there is no assignment cast between the types.
    AlterColumnType {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
        /// Type before.
        from: SqlType,
        /// Type after.
        to: SqlType,
        /// Whether `USING` is emitted.
        using: bool,
    },
    /// `SET NOT NULL`.
    SetNotNull {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `DROP NOT NULL`.
    DropNotNull {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `SET DEFAULT`.
    SetDefault {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
        /// The default.
        default: DefaultValue,
    },
    /// `DROP DEFAULT`.
    DropDefault {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `ADD GENERATED .. AS IDENTITY`.
    AddIdentity {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
        /// `ALWAYS` or `BY DEFAULT`.
        kind: IdentityKind,
    },
    /// `SET GENERATED ALWAYS|BY DEFAULT`.
    SetIdentity {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
        /// The new kind.
        kind: IdentityKind,
    },
    /// `DROP IDENTITY`.
    DropIdentity {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `DROP EXPRESSION` (generated column becomes a plain column).
    DropExpression {
        /// The table.
        table: ObjectName,
        /// Column name.
        column: String,
    },
    /// `ADD CONSTRAINT .. PRIMARY KEY`.
    AddPrimaryKey {
        /// The table.
        table: ObjectName,
        /// The key.
        key: PrimaryKey,
    },
    /// `ADD CONSTRAINT .. UNIQUE`.
    AddUnique {
        /// The table.
        table: ObjectName,
        /// The constraint.
        unique: Unique,
    },
    /// `ADD CONSTRAINT .. CHECK`.
    AddCheck {
        /// The table.
        table: ObjectName,
        /// The check.
        check: Check,
    },
    /// `ADD CONSTRAINT .. FOREIGN KEY`.
    AddForeignKey {
        /// The table.
        table: ObjectName,
        /// The key.
        key: ForeignKey,
    },
    /// `DROP CONSTRAINT` (primary key, unique, check or foreign key).
    DropConstraint {
        /// The table.
        table: ObjectName,
        /// Constraint name.
        name: String,
    },
    /// `RENAME CONSTRAINT`.
    RenameConstraint {
        /// The table.
        table: ObjectName,
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },
    /// `CREATE [UNIQUE] INDEX`.
    CreateIndex {
        /// The table.
        table: ObjectName,
        /// The index.
        index: Index,
    },
    /// `DROP INDEX` (the index lives in the table's schema).
    DropIndex {
        /// The table.
        table: ObjectName,
        /// Index name.
        name: String,
    },
    /// `ALTER INDEX .. RENAME TO`.
    RenameIndex {
        /// The table.
        table: ObjectName,
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },
    /// Runs the object's `create` SQL.
    CreateObject(SqlObject),
    /// Runs the object's `drop` SQL.
    DropObject(SqlObject),
}

/// What kind of thing a rename is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenameKind {
    /// A table.
    Table,
    /// An enum type.
    Enum,
    /// A column (the request's `scope` is the table).
    Column,
    /// A sequence.
    Sequence,
    /// An index (`scope` is the table).
    Index,
    /// A primary key, unique, check or foreign key constraint (`scope` is the table).
    Constraint,
}

impl fmt::Display for RenameKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Table => "table",
            Self::Enum => "enum",
            Self::Column => "column",
            Self::Sequence => "sequence",
            Self::Index => "index",
            Self::Constraint => "constraint",
        })
    }
}

/// A question for a [`RenameResolver`]: `created` is new, is it a rename of one of `candidates` (dropped items)?
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenameRequest<'a> {
    /// What is being renamed.
    pub kind: RenameKind,
    /// The table for columns, indexes and constraints.
    pub scope: Option<&'a str>,
    /// The new item.
    pub created: &'a str,
    /// The items that disappeared and could be its old self (for indexes, constraints and sequences: only those
    /// with an identical definition).
    pub candidates: &'a [String],
}

/// The answer to a [`RenameRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenameAnswer {
    /// A new item: create it (and drop the candidates).
    Create,
    /// A rename of `candidates[i]`.
    RenameFrom(usize),
}

/// Decides renames that `renamed_from` did not settle. The CLI implements it interactively; tests inject a table.
pub trait RenameResolver {
    /// Called once per created item that has candidates, in the order of the schema.
    fn resolve(&mut self, request: &RenameRequest<'_>) -> RenameAnswer;
}

/// A resolver that never renames: every ambiguous pair becomes create + drop (the CLI's `--no-renames`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysCreate;

impl RenameResolver for AlwaysCreate {
    fn resolve(&mut self, _request: &RenameRequest<'_>) -> RenameAnswer {
        RenameAnswer::Create
    }
}

/// A created item that could be the rename of a dropped one, and nothing settled it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AmbiguousRename {
    /// What it is.
    pub kind: RenameKind,
    /// The table for columns.
    pub scope: Option<String>,
    /// The new item.
    pub created: String,
    /// The dropped items it could come from.
    pub candidates: Vec<String>,
}

/// Why `generate` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GenerateError {
    /// The new schema is invalid ([`Model::validate`]).
    Invalid(Vec<ValidationError>),
    /// A snapshot could not be built, read or written.
    Snapshot(SnapshotError),
    /// Created and dropped items of the same kind with no `renamed_from` and no resolver: say which it is.
    AmbiguousRenames(Vec<AmbiguousRename>),
    /// `renamed_from` points at an item whose name is still in use in the old schema (a swap, or a rename onto a name
    /// that is dropped in the same migration). Split it into two migrations.
    RenameConflict(Vec<String>),
    /// An enum label is added and used (default, check, index predicate, raw object) in the same migration;
    /// PostgreSQL cannot use it before commit. Generate the enum change on its own first.
    EnumValueUsed {
        /// The enum.
        name: ObjectName,
        /// The new label.
        value: String,
        /// What uses it.
        used_by: String,
    },
    /// The resolver answered with a candidate that does not exist.
    BadRenameAnswer(String),
    /// A raw object must be dropped or recreated and has no `drop` SQL.
    MissingDropSql(ObjectName),
    /// Raw objects depend on each other in a loop.
    DependencyCycle(Vec<ObjectName>),
    /// The rendered SQL could not be linted ([`crate::lint`]).
    Lint(lint::LintError),
    /// The migration name has no usable characters.
    BadName(String),
    /// A file or folder operation failed.
    Io(String),
}

impl fmt::Display for GenerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(errors) => {
                write!(f, "the schema is invalid:")?;
                for e in errors {
                    write!(f, "\n  {e}")?;
                }
                Ok(())
            }
            Self::Snapshot(e) => write!(f, "{e}"),
            Self::AmbiguousRenames(list) => {
                write!(
                    f,
                    "cannot tell renames from creates and drops; add `renamed_from` or answer the prompt:"
                )?;
                for a in list {
                    let scope = a
                        .scope
                        .as_deref()
                        .map(|s| format!(" in {s}"))
                        .unwrap_or_default();
                    write!(
                        f,
                        "\n  {} `{}`{scope} is new; it could be renamed from: {}",
                        a.kind,
                        a.created,
                        a.candidates.join(", ")
                    )?;
                }
                Ok(())
            }
            Self::RenameConflict(list) => {
                write!(
                    f,
                    "renames that need a temporary name are not supported; split them into two migrations:"
                )?;
                for m in list {
                    write!(f, "\n  {m}")?;
                }
                Ok(())
            }
            Self::EnumValueUsed {
                name,
                value,
                used_by,
            } => write!(
                f,
                "enum {name}: the new label '{value}' is used by {used_by} in the same migration, and PostgreSQL cannot \
                 use a new label before it is committed; generate the enum change on its own first, then the rest"
            ),
            Self::BadRenameAnswer(m) => {
                write!(f, "the rename resolver gave an invalid answer: {m}")
            }
            Self::MissingDropSql(n) => write!(
                f,
                "raw object {n} must be dropped or recreated but has no `drop` SQL"
            ),
            Self::DependencyCycle(names) => {
                let names: Vec<String> = names.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "raw objects depend on each other in a loop: {}",
                    names.join(", ")
                )
            }
            Self::Lint(e) => write!(f, "cannot lint the generated SQL: {e}"),
            Self::BadName(n) => write!(
                f,
                "`{n}` cannot be turned into a migration name (use letters and digits)"
            ),
            Self::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for GenerateError {}

impl From<SnapshotError> for GenerateError {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

/// Renders changes as a migration file: each statement closed with `;`, blocks separated by a blank line.
#[must_use]
pub fn render(changes: &[Change]) -> String {
    let mut out = String::new();
    for statement in changes.iter().flat_map(Change::statements) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&statement);
        out.push_str(";\n");
    }
    out
}

/// A planned migration: the SQL, the snapshot that follows it, and the changes it was rendered from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Migration {
    /// The `migration.sql` text.
    pub sql: String,
    /// The snapshot of the new schema, chained to the previous one.
    pub snapshot: Snapshot,
    /// The ordered changes.
    pub changes: Vec<Change>,
    /// Dangerous statements found in `sql` ([`crate::lint`]). `generate` writes the migration anyway and returns it in [`Generated`]: the caller
    /// shows `lint.unacknowledged` as warnings, and `check` fails on them later.
    pub lint: lint::Report,
}

/// Diffs `prev` (or an empty schema) against `new` and plans the next migration; `None` when nothing changes.
///
/// Validates `new` first. Hints come from `renamed_from` in `new`; `resolver` settles the rest.
///
/// # Errors
/// See [`GenerateError`].
pub fn plan(
    prev: Option<&Snapshot>,
    new: &Model,
    resolver: Option<&mut dyn RenameResolver>,
) -> Result<Option<Migration>, GenerateError> {
    new.validate().map_err(GenerateError::Invalid)?;
    let empty = Model::new();
    let changes = diff(prev.map_or(&empty, |s| &s.model), new, resolver)?;
    if changes.is_empty() {
        return Ok(None);
    }
    let snapshot = Snapshot::new(new, prev.map(|s| s.id.clone()))?;
    let sql = render(&changes);
    let lint = lint::lint_sql(&sql).map_err(GenerateError::Lint)?;
    Ok(Some(Migration {
        sql,
        snapshot,
        changes,
        lint,
    }))
}
