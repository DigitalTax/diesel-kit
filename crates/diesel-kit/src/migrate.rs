//! Applies the migrations of a folder to a PostgreSQL database. Rules and failure semantics: `docs/migrate.md`.
//!
//! The library never prints: callers read the returned [`Report`] / [`Status`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use postgres::Client;
use sha2::{Digest, Sha256};

use crate::lint::{has_no_transaction, list_migrations, split_statements};

/// Key of the session advisory lock that serializes runners (the ASCII bytes of `dieselkt`).
pub const LOCK_KEY: i64 = 0x6469_6573_656c_6b74;

/// Options of [`migrate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// `lock_timeout` set for every migration: a statement that waits longer for a lock fails instead of queueing
    /// the application behind it. Default 5 seconds; [`Duration::ZERO`] disables it. Rounded down to milliseconds.
    pub lock_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lock_timeout: Duration::from_secs(5),
        }
    }
}

/// One migration applied by [`migrate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Folder name, `<NNNN>_<slug>`.
    pub name: String,
    /// How long its SQL took.
    pub duration: Duration,
}

/// What [`migrate`] did, in the order it applied it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The migrations applied by this run (empty when nothing was pending).
    pub applied: Vec<Applied>,
}

/// What [`status`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// Applied migrations, by name.
    pub applied: Vec<String>,
    /// Folder migrations not applied by name, in folder order (an older one merged later is included).
    pub pending: Vec<String>,
}

/// Why migrating failed. Messages carry migration names and PostgreSQL's own message, never connection data.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrateError {
    /// A file or folder could not be read.
    Io(String),
    /// PostgreSQL rejected something. `migration` is the failing migration, `None` for the lock or the table.
    Db {
        /// The migration being applied.
        migration: Option<String>,
        /// The SQLSTATE code (`55P03` is a lock timeout).
        sqlstate: Option<String>,
        /// PostgreSQL's message.
        message: String,
    },
    /// An applied migration's file changed since it was applied.
    Edited {
        /// The migration.
        name: String,
    },
    /// An applied migration has no folder any more.
    Missing {
        /// The migration.
        name: String,
    },
    /// A `no-transaction` migration failed midway: some of its statements may have run and it has no row.
    /// It must be idempotent so that running it again finishes the job.
    PartiallyApplied {
        /// The migration.
        name: String,
        /// The SQLSTATE code.
        sqlstate: Option<String>,
        /// PostgreSQL's message.
        message: String,
    },
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "I/O error: {m}"),
            Self::Db {
                migration: Some(n),
                message,
                ..
            } => write!(f, "migration {n} failed and was rolled back: {message}"),
            Self::Db { message, .. } => write!(f, "database error: {message}"),
            Self::Edited { name } => write!(
                f,
                "migration {name} was edited after it was applied (its sha256 differs); restore it and add a new migration"
            ),
            Self::Missing { name } => {
                write!(f, "migration {name} is applied but its folder is missing")
            }
            Self::PartiallyApplied { name, message, .. } => write!(
                f,
                "migration {name} (no-transaction) failed and may be partially applied: {message}; it must be \
                 idempotent: fix the cause (drop INVALID indexes) and run it again"
            ),
        }
    }
}

impl std::error::Error for MigrateError {}

fn parts(e: &postgres::Error) -> (Option<String>, String) {
    (
        e.code().map(|c| c.code().to_owned()),
        e.as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
    )
}

fn db(migration: Option<&str>, e: &postgres::Error) -> MigrateError {
    let (sqlstate, message) = parts(e);
    MigrateError::Db {
        migration: migration.map(str::to_owned),
        sqlstate,
        message,
    }
}

struct File {
    name: String,
    sql: String,
    sha256: String,
}

fn sha256_hex(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| char::from_digit(u32::from(n), 16).unwrap_or('0'))
        .collect()
}

fn read_files(dir: &Path) -> Result<Vec<File>, MigrateError> {
    list_migrations(dir)
        .map_err(|e| MigrateError::Io(e.to_string()))?
        .into_iter()
        .map(|(name, path)| {
            let sql = std::fs::read_to_string(&path)
                .map_err(|e| MigrateError::Io(format!("{}: {e}", path.display())))?;
            Ok(File {
                name,
                sha256: sha256_hex(&sql),
                sql,
            })
        })
        .collect()
}

/// Verifies every applied migration against the folder and returns the names still pending, in folder order.
fn pending<'a>(
    files: &'a [File],
    applied: &BTreeMap<String, String>,
) -> Result<Vec<&'a File>, MigrateError> {
    for (name, hash) in applied {
        match files.iter().find(|f| &f.name == name) {
            None => return Err(MigrateError::Missing { name: name.clone() }),
            Some(f) if &f.sha256 != hash => {
                return Err(MigrateError::Edited { name: name.clone() });
            }
            Some(_) => {}
        }
    }
    Ok(files
        .iter()
        .filter(|f| !applied.contains_key(&f.name))
        .collect())
}

fn applied_rows(client: &mut Client) -> Result<BTreeMap<String, String>, MigrateError> {
    let rows = client
        .query("SELECT name, sha256 FROM diesel_kit.migrations", &[])
        .map_err(|e| db(None, &e))?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

/// What is applied and what is pending. Only reads: no lock, no table creation (a database without the table has
/// everything pending).
///
/// # Errors
/// [`MigrateError::Edited`] / [`MigrateError::Missing`] like [`migrate`], and unreadable folders or database errors.
pub fn status(client: &mut Client, dir: impl AsRef<Path>) -> Result<Status, MigrateError> {
    let files = read_files(dir.as_ref())?;
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('diesel_kit.migrations') IS NOT NULL",
            &[],
        )
        .map_err(|e| db(None, &e))?
        .get(0);
    let applied = if exists {
        applied_rows(client)?
    } else {
        BTreeMap::new()
    };
    let pending = pending(&files, &applied)?
        .into_iter()
        .map(|f| f.name.clone())
        .collect();
    Ok(Status {
        applied: applied.into_keys().collect(),
        pending,
    })
}

/// Applies every pending migration of `dir` (`<NNNN>_<slug>/migration.sql`), in folder order.
///
/// Pending means **not in the table by name**, never by number: an older migration merged from a branch is applied
/// too. Before anything runs, every applied migration is checked against its file; an edited or missing one is an
/// error and nothing is applied. A second runner waits on the advisory lock and then finds nothing pending.
///
/// # Errors
/// See [`MigrateError`]. Migrations applied before a failing one stay applied.
pub fn migrate(
    client: &mut Client,
    dir: impl AsRef<Path>,
    options: &Options,
) -> Result<Report, MigrateError> {
    let files = read_files(dir.as_ref())?;
    let previous: String = client
        .query_one("SELECT current_setting('lock_timeout')", &[])
        .map_err(|e| db(None, &e))?
        .get(0);
    // Waiting for the other runner must not be cut short by a session `lock_timeout`.
    client
        .batch_execute("SET lock_timeout = 0")
        .map_err(|e| db(None, &e))?;
    client
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .map_err(|e| db(None, &e))?;
    let result = locked(client, &files, options);
    // Best effort: when the connection is gone the lock went with the session.
    let _ = client.execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY]);
    let _ = client.execute("SELECT set_config('lock_timeout', $1, false)", &[&previous]);
    result
}

fn locked(client: &mut Client, files: &[File], options: &Options) -> Result<Report, MigrateError> {
    client
        .batch_execute(
            "CREATE SCHEMA IF NOT EXISTS diesel_kit;
             CREATE TABLE IF NOT EXISTS diesel_kit.migrations (
                 name text PRIMARY KEY,
                 sha256 text NOT NULL,
                 applied_at timestamptz NOT NULL DEFAULT now(),
                 duration_ms bigint NOT NULL
             )",
        )
        .map_err(|e| db(None, &e))?;
    let applied = applied_rows(client)?;
    let mut report = Report::default();
    for file in pending(files, &applied)? {
        let duration = if has_no_transaction(&file.sql) {
            apply_without_transaction(client, file, options)?
        } else {
            apply_in_transaction(client, file, options)?
        };
        report.applied.push(Applied {
            name: file.name.clone(),
            duration,
        });
    }
    Ok(report)
}

const INSERT: &str =
    "INSERT INTO diesel_kit.migrations (name, sha256, duration_ms) VALUES ($1, $2, $3)";

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn apply_in_transaction(
    client: &mut Client,
    file: &File,
    options: &Options,
) -> Result<Duration, MigrateError> {
    let name = Some(file.name.as_str());
    let mut tx = client.transaction().map_err(|e| db(name, &e))?;
    tx.batch_execute(&format!(
        "SET LOCAL lock_timeout = {}",
        options.lock_timeout.as_millis()
    ))
    .map_err(|e| db(name, &e))?;
    let start = Instant::now();
    tx.batch_execute(&file.sql).map_err(|e| db(name, &e))?;
    let duration = start.elapsed();
    tx.execute(INSERT, &[&file.name, &file.sha256, &millis(duration)])
        .map_err(|e| db(name, &e))?;
    tx.commit().map_err(|e| db(name, &e))?;
    Ok(duration)
}

fn apply_without_transaction(
    client: &mut Client,
    file: &File,
    options: &Options,
) -> Result<Duration, MigrateError> {
    let name = Some(file.name.as_str());
    let previous: String = client
        .query_one("SELECT current_setting('lock_timeout')", &[])
        .map_err(|e| db(name, &e))?
        .get(0);
    client
        .batch_execute(&format!(
            "SET lock_timeout = {}",
            options.lock_timeout.as_millis()
        ))
        .map_err(|e| db(name, &e))?;
    let start = Instant::now();
    let ran = split_statements(&file.sql)
        .iter()
        .try_for_each(|s| client.batch_execute(s));
    let duration = start.elapsed();
    // restore even after a failure (a failed statement outside a transaction leaves the session usable)
    let restored = client.execute("SELECT set_config('lock_timeout', $1, false)", &[&previous]);
    if let Err(e) = ran {
        let (sqlstate, message) = parts(&e);
        return Err(MigrateError::PartiallyApplied {
            name: file.name.clone(),
            sqlstate,
            message,
        });
    }
    restored.map_err(|e| db(name, &e))?;
    client
        .execute(INSERT, &[&file.name, &file.sha256, &millis(duration)])
        .map_err(|e| db(name, &e))?;
    Ok(duration)
}
