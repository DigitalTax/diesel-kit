//! `check` for CI: the schema, the migrations and the database agree. Failures, messages and fixes: `docs/check.md`.
//!
//! The library never prints and never writes to the target database: callers read the returned [`CheckReport`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use postgres::{Client, Config, NoTls};

use crate::Model;
use crate::catalog;
use crate::generate::{self, AlwaysCreate, GenerateError};
use crate::lint::{self, Finding, LintError};
use crate::migrate::{self, MigrateError};

/// Options of [`check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// How the scratch replay applies migrations (`lock_timeout`).
    pub migrate: migrate::Options,
}

/// One migration finding that needs an acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DangerousStatement {
    /// The migration folder name.
    pub migration: String,
    /// The finding (rule, line, help).
    pub finding: Finding,
}

/// What differs for one object between the replayed migrations and the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDrift {
    /// `kind schema.name`, e.g. `index public.invoices_idx` or `column public.users.email`.
    pub object: String,
    /// Catalog lines that exist after replaying the migrations but not in the schema (usually hand-written SQL).
    pub only_after_migrations: Vec<String>,
    /// Catalog lines the schema defines but the migrations do not produce.
    pub only_in_schema: Vec<String>,
}

/// One reason `check` fails. [`Failure::id`] is stable; [`fmt::Display`] is the documented, actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Failure {
    /// `schema-not-generated`: the schema differs from the last snapshot.
    SchemaNotGenerated {
        /// One line per pending change (its SQL's first line).
        changes: Vec<String>,
    },
    /// `dangerous-migration`: statements without an `allow` acknowledgement.
    DangerousMigration {
        /// The findings, in migration order.
        statements: Vec<DangerousStatement>,
    },
    /// `lint-invalid`: a migration whose `diesel-kit:` comments cannot be read, so it cannot be linted.
    LintInvalid {
        /// What was wrong, with its file.
        message: String,
    },
    /// `replay-failed`: a migration does not apply to an empty database.
    ReplayFailed {
        /// The migration, when known.
        migration: Option<String>,
        /// PostgreSQL's (or migrate's) message.
        message: String,
    },
    /// `replay-drift`: the replayed migrations and the schema produce different databases.
    ReplayDrift {
        /// The differing objects, sorted.
        objects: Vec<ObjectDrift>,
    },
    /// `applied-edited`: an applied migration's file changed.
    AppliedEdited {
        /// The migration.
        name: String,
    },
    /// `applied-missing`: an applied migration has no folder.
    AppliedMissing {
        /// The migration.
        name: String,
    },
}

impl Failure {
    /// The stable id.
    #[must_use]
    pub fn id(&self) -> &'static str {
        match self {
            Self::SchemaNotGenerated { .. } => "schema-not-generated",
            Self::DangerousMigration { .. } => "dangerous-migration",
            Self::LintInvalid { .. } => "lint-invalid",
            Self::ReplayFailed { .. } => "replay-failed",
            Self::ReplayDrift { .. } => "replay-drift",
            Self::AppliedEdited { .. } => "applied-edited",
            Self::AppliedMissing { .. } => "applied-missing",
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.id())?;
        match self {
            Self::SchemaNotGenerated { changes } => {
                write!(
                    f,
                    "the schema has {} change(s) no migration contains; run `diesel-kit generate` and commit the result",
                    changes.len()
                )?;
                changes.iter().try_for_each(|c| write!(f, "\n  {c}"))
            }
            Self::DangerousMigration { statements } => {
                write!(
                    f,
                    "{} dangerous statement(s) without an acknowledgement; make them safe, or add \
                     `-- diesel-kit: allow <rule> -- <reason>` on the line before the statement",
                    statements.len()
                )?;
                statements.iter().try_for_each(|s| {
                    write!(
                        f,
                        "\n  {}:{}: {}: {}",
                        s.migration, s.finding.line, s.finding.rule, s.finding.message
                    )?;
                    s.finding
                        .help
                        .as_ref()
                        .map_or(Ok(()), |h| write!(f, " ({h})"))
                })
            }
            Self::LintInvalid { message } => write!(
                f,
                "a migration could not be linted: {message}; fix the `-- diesel-kit: allow <rule> -- <reason>` comment"
            ),
            Self::ReplayFailed { migration, message } => write!(
                f,
                "{} does not apply to an empty database: {message}; fix it (a migration must work from the previous ones)",
                migration.as_deref().unwrap_or("replaying the migrations")
            ),
            Self::ReplayDrift { objects } => {
                write!(
                    f,
                    "the migrations and the schema produce different databases in {} object(s); a hand-written \
                     migration changed something the schema does not say (or the reverse). Declare it in the schema \
                     and run `diesel-kit generate`, or undo it in a new migration",
                    objects.len()
                )?;
                for o in objects {
                    write!(f, "\n  {}", o.object)?;
                    o.only_after_migrations
                        .iter()
                        .try_for_each(|l| write!(f, "\n    only after migrations: {l}"))?;
                    o.only_in_schema
                        .iter()
                        .try_for_each(|l| write!(f, "\n    only in schema: {l}"))?;
                }
                Ok(())
            }
            Self::AppliedEdited { name } => write!(
                f,
                "migration {name} was edited after it was applied to the target (its sha256 differs); restore the \
                 file and put the change in a new migration"
            ),
            Self::AppliedMissing { name } => write!(
                f,
                "migration {name} is applied to the target but its folder is missing; restore it from version control"
            ),
        }
    }
}

/// The result of [`check`]: empty `failures` means the check passed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Every failure found.
    pub failures: Vec<Failure>,
    /// Checks that did not run, and why.
    pub notes: Vec<String>,
}

impl CheckReport {
    /// No failures.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Why `check` could not run at all (as opposed to finding failures).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckError {
    /// A file or folder could not be read.
    Io(String),
    /// Planning the schema failed (invalid schema, unreadable snapshot...).
    Generate(GenerateError),
    /// A database error outside the migrations: connecting, creating the scratch databases, applying the schema.
    Db(String),
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "I/O error: {m}"),
            Self::Generate(e) => write!(f, "{e}"),
            Self::Db(m) => write!(f, "scratch database error: {m}"),
        }
    }
}

impl std::error::Error for CheckError {}

fn dberr(e: &postgres::Error) -> CheckError {
    CheckError::Db(
        e.as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
    )
}

/// Scratch databases of one run, dropped (`WITH (FORCE)`) when the guard goes: also on errors and panics.
pub(crate) struct Scratch {
    admin: Client,
    config: Config,
    prefix: &'static str,
    names: Vec<String>,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    /// Connects to the server of `config`; databases are named `<prefix>_<pid hex>_<nanoseconds hex>_<n>`.
    pub(crate) fn new(config: &Config, prefix: &'static str) -> Result<Self, CheckError> {
        Ok(Self {
            admin: config.connect(NoTls).map_err(|e| dberr(&e))?,
            config: config.clone(),
            prefix,
            names: Vec::new(),
        })
    }

    /// Creates a database with a unique name and returns a connection to it.
    pub(crate) fn create(&mut self) -> Result<Client, CheckError> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!(
            "{}_{:x}_{:x}_{}",
            self.prefix,
            std::process::id(),
            nanos,
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        self.admin
            .batch_execute(&format!("CREATE DATABASE \"{name}\""))
            .map_err(|e| dberr(&e))?;
        self.names.push(name.clone());
        let mut config = self.config.clone();
        config.dbname(&name);
        config.connect(NoTls).map_err(|e| dberr(&e))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for name in &self.names {
            // best effort: the connections of the check are already closed or killed by FORCE
            let _ = self
                .admin
                .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"));
        }
    }
}

/// Runs every check and reports every failure.
///
/// - `scratch`: connection settings of a server where the role may `CREATE DATABASE` (and nothing more). Two
///   databases are created and dropped; use the PostgreSQL major version of production. Without TLS.
/// - `dir`: the migrations folder; `schema`: the schema as code.
/// - `target`: a database whose applied migrations are verified (read only); `None` skips that check.
///
/// # Errors
/// [`CheckError`] when a check could not run; failures found are in the report, not errors.
#[allow(clippy::too_many_lines, reason = "one pass per check, in order")]
pub fn check(
    scratch: &Config,
    dir: impl AsRef<Path>,
    schema: &Model,
    target: Option<&mut Client>,
    options: &Options,
) -> Result<CheckReport, CheckError> {
    let dir = dir.as_ref();
    let mut report = CheckReport::default();

    // 1. the schema has a migration
    let latest = generate::latest_snapshot(dir).map_err(CheckError::Generate)?;
    let pending = generate::plan(
        latest.as_ref().map(|l| &l.snapshot),
        schema,
        Some(&mut AlwaysCreate),
    )
    .map_err(CheckError::Generate)?;
    if let Some(m) = &pending {
        let changes = m
            .changes
            .iter()
            .map(|c| {
                let sql = generate::render(std::slice::from_ref(c));
                sql.lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_owned()
            })
            .collect();
        report
            .failures
            .push(Failure::SchemaNotGenerated { changes });
    }

    // 2. dangerous migrations: each file on its own, so one bad comment does not hide the others
    let mut statements = Vec::new();
    let mut invalid = Vec::new();
    for (migration, file) in
        lint::list_migrations(dir, false).map_err(|e| CheckError::Io(e.to_string()))?
    {
        let sql = std::fs::read_to_string(&file)
            .map_err(|e| CheckError::Io(format!("{}: {e}", file.display())))?;
        match lint::lint_sql(&sql) {
            Ok(r) => {
                statements.extend(
                    r.unacknowledged
                        .into_iter()
                        .map(|finding| DangerousStatement {
                            migration: migration.clone(),
                            finding,
                        }),
                );
            }
            Err(LintError::Io(m)) => return Err(CheckError::Io(m)),
            Err(e) => invalid.push(Failure::LintInvalid {
                message: format!("{migration}: {e}"),
            }),
        }
    }
    if !statements.is_empty() {
        report
            .failures
            .push(Failure::DangerousMigration { statements });
    }
    report.failures.extend(invalid);

    // 3. applied files
    if let Some(client) = target {
        match migrate::status(client, dir) {
            Ok(_) => {}
            Err(MigrateError::Edited { name }) => {
                report.failures.push(Failure::AppliedEdited { name });
            }
            Err(MigrateError::Missing { name }) => {
                report.failures.push(Failure::AppliedMissing { name });
            }
            Err(MigrateError::Io(m)) => return Err(CheckError::Io(m)),
            Err(e) => return Err(CheckError::Db(e.to_string())),
        }
    }

    // 4. replay
    let mut scratch_dbs = Scratch::new(scratch, "dk_check")?;
    let mut replayed = scratch_dbs.create()?;
    match migrate::migrate(&mut replayed, dir, &options.migrate) {
        Ok(_) => {}
        Err(MigrateError::Io(m)) => return Err(CheckError::Io(m)),
        Err(e) => {
            let migration = match &e {
                MigrateError::Db { migration, .. } => migration.clone(),
                MigrateError::TransactionControl { name, .. }
                | MigrateError::PartiallyApplied { name, .. } => Some(name.clone()),
                _ => None,
            };
            report.failures.push(Failure::ReplayFailed {
                migration,
                message: e.to_string(),
            });
            report
                .notes
                .push("replay-drift skipped: the migrations do not replay".to_owned());
            return Ok(report);
        }
    }
    let after_migrations = catalog::dump_keyed(&mut replayed).map_err(|e| dberr(&e))?;
    drop(replayed);

    let mut fresh = scratch_dbs.create()?;
    if let Some(m) = generate::plan(None, schema, None).map_err(CheckError::Generate)? {
        let mut tx = fresh.transaction().map_err(|e| dberr(&e))?;
        tx.batch_execute(&m.sql).map_err(|e| dberr(&e))?;
        tx.commit().map_err(|e| dberr(&e))?;
    }
    let from_schema = catalog::dump_keyed(&mut fresh).map_err(|e| dberr(&e))?;

    let mut objects: BTreeMap<String, ObjectDrift> = BTreeMap::new();
    let mut side = |lines: &[(String, String)], other: &[(String, String)], migrations: bool| {
        let other: BTreeSet<_> = other.iter().map(|(_, l)| l).collect();
        for (key, l) in lines
            .iter()
            .filter(|(_, l)| !catalog::is_drift(l) && !other.contains(l))
        {
            let o = objects.entry(key.clone()).or_insert_with(|| ObjectDrift {
                object: key.clone(),
                only_after_migrations: Vec::new(),
                only_in_schema: Vec::new(),
            });
            if migrations {
                &mut o.only_after_migrations
            } else {
                &mut o.only_in_schema
            }
            .push(l.clone());
        }
    };
    side(&after_migrations, &from_schema, true);
    side(&from_schema, &after_migrations, false);
    if !objects.is_empty() {
        report.failures.push(Failure::ReplayDrift {
            objects: objects.into_values().collect(),
        });
    }
    Ok(report)
}
