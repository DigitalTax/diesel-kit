//! `pull`: reads an existing PostgreSQL database and writes its schema in Rust, plus a baseline snapshot, so a project
//! with no diesel-kit history can start using it. What is read, what becomes raw SQL and what is refused:
//! `docs/pull.md`.
//!
//! Three layers, from library to thin:
//!
//! 1. [`introspect`]: `pg_catalog` -> [`Model`] (reusable: `push` diffs it against the schema).
//! 2. [`to_rust`]: [`Model`] -> the text of a `schema!` definition (pure, deterministic).
//! 3. [`pull`]: both, plus the files: the Rust source and `migrations/0000_pull/{migration.sql,snapshot.json}`.
//!
//! The library never prints.

mod introspect;
mod rust;

use std::fmt;
use std::path::{Path, PathBuf};

use postgres::Client;

use crate::model::Model;
use crate::snapshot::{SNAPSHOT_FILE_NAME, Snapshot, SnapshotError};
use crate::validate::ValidationError;

pub use introspect::introspect;
pub use rust::to_rust;

/// The folder [`pull`] writes inside the migrations folder.
pub const BASELINE_FOLDER: &str = "0000_pull";

/// The comment that opens the baseline's `migration.sql`; the statements that create the schema follow it.
pub const BASELINE_HEADER: &str = "\
-- Baseline written by `diesel-kit pull`: creates the schema of the database this project started from.
-- A fresh database gets it from `migrate`. A database that already has this schema (the one pulled from, staging,
-- production) must not run it: record it once with `migrate::mark_applied(.., \"0000_pull\")`.
-- Do not edit it: an applied migration whose file changed is an error.

";

/// Options of [`introspect`] and [`pull`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// The schemas to read. Empty (the default) reads every schema that is not `pg_*`, `information_schema` or
    /// `diesel_kit` and does not belong to an extension. A name that is not one of those is
    /// [`PullError::UnknownSchema`].
    pub schemas: Vec<String>,
    /// Schemas never read (`import_drizzle` leaves out Drizzle's migrations schema).
    pub(crate) exclude: Vec<String>,
}

impl Options {
    /// Reads only these schemas.
    #[must_use]
    pub fn schemas<S: Into<String>>(mut self, schemas: impl IntoIterator<Item = S>) -> Self {
        self.schemas = schemas.into_iter().map(Into::into).collect();
        self
    }
}

/// Why pulling failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullError {
    /// PostgreSQL rejected a query (its own message, never connection data).
    Db(String),
    /// The database has something the model cannot hold, not even as raw SQL. Nothing is dropped silently.
    Unsupported {
        /// What it is, such as `table public.events` or `column public.t.c`.
        object: String,
        /// Why it cannot be pulled.
        reason: String,
    },
    /// [`Options::schemas`] names a schema that does not exist or is excluded.
    UnknownSchema(String),
    /// The pulled model does not pass [`Model::validate`] (so `generate` would refuse it).
    Invalid(Vec<ValidationError>),
    /// The snapshot could not be built or written.
    Snapshot(SnapshotError),
    /// The schema file already exists: pull never overwrites.
    SchemaFileExists(PathBuf),
    /// The migrations folder is not empty: pull starts a project, it does not join one.
    HasHistory(PathBuf),
    /// The catalog changed while it was being read (DDL running at the same time) and three attempts did not
    /// find a quiet moment. Rerun when no DDL is running.
    ConcurrentDdl,
    /// A file or folder operation failed.
    Io(String),
}

impl fmt::Display for PullError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(m) => write!(f, "database error: {m}"),
            Self::Unsupported { object, reason } => {
                write!(f, "{object} cannot be pulled: {reason}")
            }
            Self::UnknownSchema(s) => write!(f, "schema `{s}` does not exist or is not pullable"),
            Self::Invalid(errors) => {
                write!(f, "the pulled schema is invalid:")?;
                for e in errors {
                    write!(f, "\n  {e}")?;
                }
                Ok(())
            }
            Self::Snapshot(e) => write!(f, "{e}"),
            Self::SchemaFileExists(p) => {
                write!(f, "{} already exists; pull never overwrites", p.display())
            }
            Self::HasHistory(p) => write!(
                f,
                "{} is not empty: pull starts a project with no migrations",
                p.display()
            ),
            Self::ConcurrentDdl => write!(
                f,
                "the catalog changed while it was being read (DDL is running); rerun when no DDL is running"
            ),
            Self::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for PullError {}

impl From<SnapshotError> for PullError {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

/// What [`pull`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pulled {
    /// The pulled schema (also what `schema_file` defines).
    pub model: Model,
    /// The Rust source written.
    pub schema_file: PathBuf,
    /// The baseline folder, `<migrations_dir>/0000_pull`.
    pub baseline: PathBuf,
}

/// Refuses an existing `schema_file` or a `migrations_dir` with entries: a baseline starts a project.
pub(crate) fn ensure_fresh(schema_file: &Path, dir: &Path) -> Result<(), PullError> {
    if schema_file.exists() {
        return Err(PullError::SchemaFileExists(schema_file.to_owned()));
    }
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(PullError::HasHistory(dir.to_owned()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(dir, &e)),
    }
}

/// Validates `model`, then writes `schema_file` ([`to_rust`]) and `<dir>/<folder>/` with the snapshot and a
/// `migration.sql` of `header`, the SQL that creates the schema from empty, and `data` (appended as is). Returns the
/// folder.
pub(crate) fn write_baseline(
    model: &Model,
    schema_file: &Path,
    dir: &Path,
    folder: &str,
    header: &str,
    data: &str,
) -> Result<PathBuf, PullError> {
    model.validate().map_err(PullError::Invalid)?;
    // The migration that creates the whole schema from empty, as `generate` would write it.
    let planned =
        crate::generate::plan(None, model, None).map_err(|e| PullError::Io(e.to_string()))?;
    let (snapshot, statements) = match planned {
        Some(m) => (m.snapshot, m.sql),
        None => (Snapshot::new(model, None)?, String::new()),
    };
    let source = to_rust(model);

    if let Some(parent) = schema_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| io(parent, &e))?;
    }
    let baseline = dir.join(folder);
    std::fs::create_dir_all(&baseline).map_err(|e| io(&baseline, &e))?;
    let sql = baseline.join(crate::generate::MIGRATION_FILE_NAME);
    std::fs::write(&sql, format!("{header}{statements}{data}")).map_err(|e| io(&sql, &e))?;
    snapshot.write(baseline.join(SNAPSHOT_FILE_NAME))?;
    std::fs::write(schema_file, source).map_err(|e| io(schema_file, &e))?;
    Ok(baseline)
}

fn io(path: &Path, e: &std::io::Error) -> PullError {
    PullError::Io(format!("{}: {e}", path.display()))
}

/// Reads the database and writes `schema_file` (Rust, see [`to_rust`]) and `<migrations_dir>/0000_pull/` with the
/// baseline `snapshot.json` and a `migration.sql` that creates the schema ([`BASELINE_HEADER`]).
///
/// Refuses to start when `schema_file` exists or `migrations_dir` has entries, and validates the model before writing
/// anything.
///
/// # Errors
/// See [`PullError`].
pub fn pull(
    client: &mut Client,
    schema_file: impl AsRef<Path>,
    migrations_dir: impl AsRef<Path>,
    options: &Options,
) -> Result<Pulled, PullError> {
    let (schema_file, dir) = (schema_file.as_ref(), migrations_dir.as_ref());
    ensure_fresh(schema_file, dir)?;
    let model = introspect(client, options)?;
    let baseline = write_baseline(
        &model,
        schema_file,
        dir,
        BASELINE_FOLDER,
        BASELINE_HEADER,
        "",
    )?;
    Ok(Pulled {
        model,
        schema_file: schema_file.to_owned(),
        baseline,
    })
}
