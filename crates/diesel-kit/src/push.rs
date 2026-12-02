//! `push` for development: makes a database match the schema without writing a migration. Rules: `docs/push.md`.
//!
//! The library never prints and never asks: a change that can lose data comes back as [`PushError::Destructive`]
//! and the caller confirms and calls again with [`Options::allow_destructive`].

use std::fmt;
use std::time::Duration;

use postgres::{Client, Config};

use crate::Model;
use crate::check::{CheckError, Scratch};
use crate::generate::{self, Change, GenerateError, RenameResolver};
use crate::migrate::{self, MigrateError};
use crate::pull::{self, PullError};

/// Options of [`push`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Push even if the database has migrations recorded in `diesel_kit.migrations` (it then no longer matches them).
    pub force: bool,
    /// Apply changes that can lose data: dropping a table, a column or a sequence, changing a column's type,
    /// removing or reordering enum labels.
    pub allow_destructive: bool,
    /// `SET LOCAL lock_timeout` of the push transaction, as in [`migrate::Options`]. Default 5 seconds.
    pub lock_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            force: false,
            allow_destructive: false,
            lock_timeout: migrate::Options::default().lock_timeout,
        }
    }
}

impl Options {
    /// Sets [`Options::force`].
    #[must_use]
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Sets [`Options::allow_destructive`].
    #[must_use]
    pub fn allow_destructive(mut self, allow: bool) -> Self {
        self.allow_destructive = allow;
        self
    }
}

/// What [`push`] applied.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pushed {
    /// The SQL run, in one transaction.
    pub sql: String,
    /// The changes it was rendered from.
    pub changes: Vec<Change>,
}

/// Why pushing failed. Nothing was changed in the target database.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushError {
    /// The database has migrations applied: it is managed by `migrate`. Pass [`Options::force`] to push anyway.
    HasMigrations {
        /// The recorded migrations.
        applied: Vec<String>,
    },
    /// The push can lose data. Show `statements`, confirm, and call again with [`Options::allow_destructive`].
    Destructive {
        /// The whole SQL that would run.
        sql: String,
        /// The first line of each destructive statement (`DROP TABLE "public"."t";`).
        statements: Vec<String>,
    },
    /// The schema is invalid, or a rename is ambiguous and there is no resolver.
    Generate(GenerateError),
    /// The target or the scratch database could not be read into a model.
    Pull(PullError),
    /// The scratch database could not be created or the schema could not be applied to it.
    Scratch(String),
    /// PostgreSQL rejected the push (rolled back), or taking the lock failed.
    Db {
        /// The SQLSTATE code (`55P03` is a lock timeout).
        sqlstate: Option<String>,
        /// PostgreSQL's message.
        message: String,
    },
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HasMigrations { applied } => write!(
                f,
                "the database has {} migration(s) applied ({}): use migrate, or force the push",
                applied.len(),
                applied.join(", ")
            ),
            Self::Destructive { statements, .. } => {
                write!(f, "the push can lose data; confirm to run:")?;
                for s in statements {
                    write!(f, "\n  {s}")?;
                }
                Ok(())
            }
            Self::Generate(e) => write!(f, "{e}"),
            Self::Pull(e) => write!(f, "{e}"),
            Self::Scratch(m) => write!(f, "scratch database error: {m}"),
            Self::Db { message, .. } => {
                write!(f, "the push failed and was rolled back: {message}")
            }
        }
    }
}

impl std::error::Error for PushError {}

impl From<MigrateError> for PushError {
    fn from(e: MigrateError) -> Self {
        match e {
            MigrateError::Db {
                sqlstate, message, ..
            } => Self::Db { sqlstate, message },
            other => Self::Db {
                sqlstate: None,
                message: other.to_string(),
            },
        }
    }
}

fn db(e: &postgres::Error) -> PushError {
    PushError::Db {
        sqlstate: e.code().map(|c| c.code().to_owned()),
        message: e
            .as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
    }
}

fn scratch_err(e: CheckError) -> PushError {
    PushError::Scratch(match e {
        CheckError::Db(m) | CheckError::Io(m) => m,
        other => other.to_string(),
    })
}

/// Makes `client`'s database match `schema` and returns what it ran; `None` when it already matches.
///
/// Both sides are compared as PostgreSQL stores them: the schema is applied to a scratch database on the server of
/// `scratch` (the role needs `CREATE DATABASE`; it is dropped on every path), then that database and the target are
/// read with [`pull::introspect`] and diffed. So a default or check spelled differently from PostgreSQL's own text
/// is not a change, and a second push finds nothing to do. `renamed_from` hints of `schema` are honoured; `resolver`
/// settles the remaining ambiguous renames (without one they are errors).
///
/// Everything runs under the advisory lock of [`migrate`], and the SQL in one transaction with
/// [`Options::lock_timeout`].
///
/// # Errors
/// See [`PushError`]. On any error nothing was changed in the target.
pub fn push(
    client: &mut Client,
    scratch: &Config,
    schema: &Model,
    resolver: Option<&mut dyn RenameResolver>,
    options: &Options,
) -> Result<Option<Pushed>, PushError> {
    let Some(create) = generate::plan(None, schema, None).map_err(PushError::Generate)? else {
        // an empty schema: the scratch side is an empty model
        return migrate::with_lock(client, |c, _| locked(c, &Model::new(), resolver, options));
    };
    let mut scratch_dbs = Scratch::new(scratch, "dk_push").map_err(scratch_err)?;
    let mut fresh = scratch_dbs.create().map_err(scratch_err)?;
    fresh
        .batch_execute(&format!("BEGIN; {} COMMIT;", create.sql))
        .map_err(|e| PushError::Scratch(db(&e).to_string()))?;
    let mut wanted =
        pull::introspect(&mut fresh, &pull::Options::default()).map_err(PushError::Pull)?;
    drop(fresh);
    copy_rename_hints(schema, &mut wanted);
    migrate::with_lock(client, |c, _| locked(c, &wanted, resolver, options))
}

fn locked(
    client: &mut Client,
    wanted: &Model,
    resolver: Option<&mut dyn RenameResolver>,
    options: &Options,
) -> Result<Option<Pushed>, PushError> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('diesel_kit.migrations') IS NOT NULL",
            &[],
        )
        .map_err(|e| db(&e))?
        .get(0);
    if exists && !options.force {
        let applied: Vec<String> = client
            .query("SELECT name FROM diesel_kit.migrations ORDER BY name", &[])
            .map_err(|e| db(&e))?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if !applied.is_empty() {
            return Err(PushError::HasMigrations { applied });
        }
    }
    let current = pull::introspect(client, &pull::Options::default()).map_err(PushError::Pull)?;
    let changes = generate::diff(&current, wanted, resolver).map_err(PushError::Generate)?;
    if changes.is_empty() {
        return Ok(None);
    }
    let sql = generate::render(&changes);
    let statements: Vec<String> = changes
        .iter()
        .filter(|c| {
            matches!(
                c,
                Change::DropTable(_)
                    | Change::DropColumn { .. }
                    | Change::AlterColumnType { .. }
                    | Change::RecreateEnum(_)
                    | Change::DropSequence(_)
            )
        })
        .map(|c| {
            let sql = generate::render(std::slice::from_ref(c));
            sql.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_owned()
        })
        .collect();
    if !statements.is_empty() && !options.allow_destructive {
        return Err(PushError::Destructive { sql, statements });
    }
    let mut tx = client.transaction().map_err(|e| db(&e))?;
    tx.batch_execute(&format!(
        "SET LOCAL lock_timeout = {}",
        migrate::lock_timeout_ms(options.lock_timeout)
    ))
    .map_err(|e| db(&e))?;
    tx.batch_execute(&sql).map_err(|e| db(&e))?;
    tx.commit().map_err(|e| db(&e))?;
    Ok(Some(Pushed { sql, changes }))
}

/// Introspection loses `renamed_from`: put the schema's hints back on the same tables, enums and columns.
fn copy_rename_hints(schema: &Model, wanted: &mut Model) {
    for e in &mut wanted.enums {
        if let Some(s) = schema.enums.iter().find(|s| s.name == e.name) {
            e.renamed_from.clone_from(&s.renamed_from);
        }
    }
    for t in &mut wanted.tables {
        let Some(s) = schema.tables.iter().find(|s| s.name == t.name) else {
            continue;
        };
        t.renamed_from.clone_from(&s.renamed_from);
        for c in &mut t.columns {
            if let Some(sc) = s.columns.iter().find(|sc| sc.name == c.name) {
                c.renamed_from.clone_from(&sc.renamed_from);
            }
        }
    }
}
