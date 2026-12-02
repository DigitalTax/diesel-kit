//! `import_drizzle`: continue a Drizzle project with diesel-kit. Rules and limits: `docs/import-drizzle.md`.
//!
//! The Drizzle migrations are replayed into a scratch database, which is read like [`crate::pull`] reads a database:
//! hand-written migrations, triggers, functions, policies and data changes are all in it, and Drizzle's snapshots
//! (which miss them) are not needed. The real database is checked against the replay, the project gets a baseline
//! (`0000_drizzle`) and the real database records it as applied. The library never prints.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use postgres::{Client, Config};
use serde::Deserialize;

use crate::check::{CheckError, Scratch};
use crate::generate::{self, AlwaysCreate};
use crate::migrate::{self, MigrateError};
use crate::model::{Model, ObjectName};
use crate::pull::{self, PullError};

/// The baseline folder [`import_drizzle`] writes inside the migrations folder.
pub const BASELINE_FOLDER: &str = "0000_drizzle";

/// The comment that opens the baseline's `migration.sql`.
pub const BASELINE_HEADER: &str = "\
-- Baseline written by `diesel-kit import-drizzle`: the schema and the data the Drizzle migrations left, replayed.
-- A fresh database gets it from `migrate`. The database the project ran Drizzle on already has it and records it as
-- applied. Do not edit it: an applied migration whose file changed is an error.

";

/// Options of [`import_drizzle`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// The schema of Drizzle's migrations table (`migrationsSchema`), default `drizzle`. Never read into the model.
    pub migrations_schema: String,
    /// Drizzle's migrations table (`migrationsTable`), default `__drizzle_migrations`.
    pub migrations_table: String,
    /// Record the baseline as applied in the real database. Default `true`.
    pub record: bool,
    /// Which schemas to read, as [`pull::Options::schemas`]. Empty: all.
    pub schemas: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            migrations_schema: "drizzle".into(),
            migrations_table: "__drizzle_migrations".into(),
            record: true,
            schemas: Vec::new(),
        }
    }
}

impl Options {
    /// Sets [`Options::record`].
    #[must_use]
    pub fn record(mut self, record: bool) -> Self {
        self.record = record;
        self
    }

    /// Sets [`Options::schemas`].
    #[must_use]
    pub fn schemas<S: Into<String>>(mut self, schemas: impl IntoIterator<Item = S>) -> Self {
        self.schemas = schemas.into_iter().map(Into::into).collect();
        self
    }
}

/// What [`import_drizzle`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Imported {
    /// The schema the Drizzle migrations build (also what `schema_file` defines).
    pub model: Model,
    /// The Rust source written.
    pub schema_file: PathBuf,
    /// The baseline folder, `<migrations_dir>/0000_drizzle`.
    pub baseline: PathBuf,
    /// The Drizzle migrations replayed, in journal order.
    pub migrations: Vec<String>,
    /// Tables whose rows (left by the migrations) the baseline inserts.
    pub data_tables: Vec<String>,
    /// Applied Drizzle migrations whose file changed since (the database was still checked against the files).
    pub edited: Vec<String>,
    /// Whether the baseline was recorded as applied in the real database.
    pub recorded: bool,
}

/// Why importing failed. Nothing is written when it fails before the files (every case but `Migrate`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportError {
    /// `meta/_journal.json` or a migration file is missing or unreadable, or the journal is not PostgreSQL's.
    Journal(String),
    /// The real database has not applied these Drizzle migrations: run `drizzle-kit migrate` first.
    NotApplied(Vec<String>),
    /// A Drizzle migration fails on an empty database.
    Replay {
        /// The migration (its journal tag).
        migration: String,
        /// PostgreSQL's message.
        message: String,
    },
    /// The real database differs from the replayed migrations (changes made outside them).
    Drift {
        /// What would make the real database match the migrations, one statement per line.
        changes: Vec<String>,
    },
    /// The data left by the migrations cannot be ordered: these tables reference each other in a loop.
    DataCycle(Vec<String>),
    /// Reading a database into the model, or writing the files, failed (the same errors as `pull`).
    Pull(PullError),
    /// The scratch database could not be created.
    Scratch(String),
    /// A query failed.
    Db(String),
    /// Recording the baseline failed after the files were written: run `diesel-kit mark-applied 0000_drizzle`.
    Migrate(MigrateError),
    /// Drizzle's migrations table is in `public`, which is not supported.
    MigrationsInPublic,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(m) => write!(f, "cannot read the Drizzle project: {m}"),
            Self::NotApplied(names) => write!(
                f,
                "the database has not applied these Drizzle migrations, run `drizzle-kit migrate` first: {}",
                names.join(", ")
            ),
            Self::Replay { migration, message } => write!(
                f,
                "Drizzle migration {migration} fails on an empty database: {message}"
            ),
            Self::Drift { changes } => {
                write!(
                    f,
                    "the database differs from what its Drizzle migrations build; to match them it would need:"
                )?;
                for c in changes {
                    write!(f, "\n  {c}")?;
                }
                Ok(())
            }
            Self::DataCycle(tables) => write!(
                f,
                "the migrations leave rows in tables that reference each other in a loop: {}",
                tables.join(", ")
            ),
            Self::Pull(e) => write!(f, "{e}"),
            Self::Scratch(m) => write!(f, "scratch database error: {m}"),
            Self::Db(m) => write!(f, "database error: {m}"),
            Self::Migrate(e) => write!(
                f,
                "the files were written but recording {BASELINE_FOLDER} failed ({e}); run `diesel-kit mark-applied {BASELINE_FOLDER}`"
            ),
            Self::MigrationsInPublic => write!(
                f,
                "Drizzle's migrations table in the public schema is not supported"
            ),
        }
    }
}

impl std::error::Error for ImportError {}

fn db(e: &postgres::Error) -> ImportError {
    ImportError::Db(
        e.as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
    )
}

#[derive(Deserialize)]
struct Journal {
    dialect: String,
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    when: i64,
    tag: String,
}

struct DrizzleMigration {
    tag: String,
    when: i64,
    sql: String,
}

fn read_project(dir: &Path) -> Result<Vec<DrizzleMigration>, ImportError> {
    let journal_path = dir.join("meta").join("_journal.json");
    let text = std::fs::read_to_string(&journal_path)
        .map_err(|e| ImportError::Journal(format!("{}: {e}", journal_path.display())))?;
    let journal: Journal = serde_json::from_str(&text)
        .map_err(|e| ImportError::Journal(format!("{}: {e}", journal_path.display())))?;
    if journal.dialect != "postgresql" {
        return Err(ImportError::Journal(format!(
            "dialect `{}`: only postgresql is supported",
            journal.dialect
        )));
    }
    journal
        .entries
        .into_iter()
        .map(|e| {
            // tags come from the journal: no path tricks
            if e.tag.contains(['/', '\\']) || e.tag.starts_with('.') {
                return Err(ImportError::Journal(format!("bad tag `{}`", e.tag)));
            }
            let path = dir.join(format!("{}.sql", e.tag));
            let sql = std::fs::read_to_string(&path)
                .map_err(|err| ImportError::Journal(format!("{}: {err}", path.display())))?;
            Ok(DrizzleMigration {
                tag: e.tag,
                when: e.when,
                sql,
            })
        })
        .collect()
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn qualified(name: &ObjectName) -> String {
    format!("{}.{}", quote(&name.schema), quote(&name.name))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Reads the Drizzle project in `drizzle_dir`, replays it on the server of `scratch`, and writes `schema_file` and
/// `<migrations_dir>/0000_drizzle/`. With `live` (the database the project ran Drizzle on) it first checks that
/// every Drizzle migration is applied there and that the database matches the replay, and afterwards records the
/// baseline as applied ([`Options::record`]), so `migrate` has nothing to run and `generate` nothing to write.
///
/// # Errors
/// See [`ImportError`]. `schema_file` must not exist and `migrations_dir` must be empty, as for `pull`.
pub fn import_drizzle(
    drizzle_dir: impl AsRef<Path>,
    scratch: &Config,
    mut live: Option<&mut Client>,
    schema_file: impl AsRef<Path>,
    migrations_dir: impl AsRef<Path>,
    options: &Options,
) -> Result<Imported, ImportError> {
    let (schema_file, dir) = (schema_file.as_ref(), migrations_dir.as_ref());
    if options.migrations_schema == ObjectName::PUBLIC {
        return Err(ImportError::MigrationsInPublic);
    }
    pull::ensure_fresh(schema_file, dir).map_err(ImportError::Pull)?;
    let migrations = read_project(drizzle_dir.as_ref())?;

    let edited = match live.as_deref_mut() {
        Some(client) => applied_check(client, &migrations, options)?,
        None => Vec::new(),
    };

    let mut scratch_dbs = Scratch::new(scratch, "dk_import").map_err(scratch_err)?;
    let mut replay = scratch_dbs.create().map_err(scratch_err)?;
    for m in &migrations {
        replay
            .batch_execute(&format!("BEGIN;\n{}\n;COMMIT;", m.sql))
            .map_err(|e| ImportError::Replay {
                migration: m.tag.clone(),
                message: e
                    .as_db_error()
                    .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
            })?;
    }
    let mut pull_options = pull::Options::default().schemas(options.schemas.clone());
    let model = pull::introspect(&mut replay, &pull_options).map_err(ImportError::Pull)?;

    if let Some(client) = live.as_deref_mut() {
        pull_options.exclude = vec![options.migrations_schema.clone()];
        let current = pull::introspect(client, &pull_options).map_err(ImportError::Pull)?;
        let changes = generate::diff(&current, &model, Some(&mut AlwaysCreate))
            .map_err(|e| ImportError::Db(e.to_string()))?;
        if !changes.is_empty() {
            let changes = changes
                .iter()
                .map(|c| {
                    generate::render(std::slice::from_ref(c))
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .trim()
                        .to_owned()
                })
                .collect();
            return Err(ImportError::Drift { changes });
        }
    }

    let (data, data_tables) = data_sql(&mut replay, &model)?;
    drop(replay);
    drop(scratch_dbs);
    let baseline = pull::write_baseline(
        &model,
        schema_file,
        dir,
        BASELINE_FOLDER,
        BASELINE_HEADER,
        &data,
    )
    .map_err(ImportError::Pull)?;

    let recorded = match live {
        Some(client) if options.record => {
            migrate::mark_applied(client, dir, BASELINE_FOLDER).map_err(ImportError::Migrate)?;
            true
        }
        _ => false,
    };
    Ok(Imported {
        model,
        schema_file: schema_file.to_owned(),
        baseline,
        migrations: migrations.into_iter().map(|m| m.tag).collect(),
        data_tables,
        edited,
        recorded,
    })
}

fn scratch_err(e: CheckError) -> ImportError {
    ImportError::Scratch(match e {
        CheckError::Db(m) | CheckError::Io(m) => m,
        other => other.to_string(),
    })
}

/// Every journal entry must have a row in Drizzle's table (matched by `created_at`, as Drizzle does). Returns the
/// applied entries whose file hash changed.
fn applied_check(
    client: &mut Client,
    migrations: &[DrizzleMigration],
    options: &Options,
) -> Result<Vec<String>, ImportError> {
    let table = format!(
        "{}.{}",
        quote(&options.migrations_schema),
        quote(&options.migrations_table)
    );
    let exists: bool = client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
        .map_err(|e| db(&e))?
        .get(0);
    let rows: BTreeMap<i64, String> = if exists {
        client
            .query(
                &format!("SELECT created_at::bigint, hash::text FROM {table}"),
                &[],
            )
            .map_err(|e| db(&e))?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    } else {
        BTreeMap::new()
    };
    let pending: Vec<String> = migrations
        .iter()
        .filter(|m| !rows.contains_key(&m.when))
        .map(|m| m.tag.clone())
        .collect();
    if !pending.is_empty() {
        return Err(ImportError::NotApplied(pending));
    }
    Ok(migrations
        .iter()
        .filter(|m| rows.get(&m.when) != Some(&migrate::sha256_hex(&m.sql)))
        .map(|m| m.tag.clone())
        .collect())
}

/// `INSERT`s for the rows the migrations left (tables in foreign-key order) and `setval`s for used sequences.
fn data_sql(client: &mut Client, model: &Model) -> Result<(String, Vec<String>), ImportError> {
    let mut rows: BTreeMap<&ObjectName, String> = BTreeMap::new();
    for table in &model.tables {
        let json: Option<String> = client
            .query_one(
                &format!(
                    "SELECT json_agg(t ORDER BY t::text)::text FROM {} t",
                    qualified(&table.name)
                ),
                &[],
            )
            .map_err(|e| db(&e))?
            .get(0);
        if let Some(json) = json {
            rows.insert(&table.name, json);
        }
    }
    let mut out = String::new();
    let mut done: BTreeSet<&ObjectName> = BTreeSet::new();
    let mut data_tables = Vec::new();
    // Kahn's order over the tables that have rows; self references are fine within one statement.
    while done.len() < rows.len() {
        let ready: Vec<&ObjectName> = rows
            .keys()
            .copied()
            .filter(|name| !done.contains(name))
            .filter(|name| {
                model.tables.iter().filter(|t| &t.name == *name).all(|t| {
                    t.foreign_keys.iter().all(|fk| {
                        &fk.references == *name
                            || !rows.contains_key(&fk.references)
                            || done.contains(&fk.references)
                    })
                })
            })
            .collect();
        if ready.is_empty() {
            return Err(ImportError::DataCycle(
                rows.keys()
                    .filter(|n| !done.contains(*n))
                    .map(ToString::to_string)
                    .collect(),
            ));
        }
        for name in ready {
            let table = model
                .tables
                .iter()
                .find(|t| &t.name == name)
                .ok_or_else(|| ImportError::Db(format!("{name} is not in the model")))?;
            let columns: Vec<String> = table
                .columns
                .iter()
                .filter(|c| c.generated.is_none())
                .map(|c| quote(&c.name))
                .collect();
            let json = &rows[name];
            let mut tag = "$dk$".to_owned();
            while json.contains(&tag) {
                tag.insert(tag.len() - 1, 'x');
            }
            let columns = columns.join(", ");
            let _ = write!(
                out,
                "\nINSERT INTO {} ({columns}) OVERRIDING SYSTEM VALUE\nSELECT {columns} FROM json_populate_recordset(NULL::{}, {tag}{json}{tag});\n",
                qualified(name),
                qualified(name),
            );
            data_tables.push(name.to_string());
            done.insert(name);
        }
    }
    sequence_sql(client, &mut out)?;
    Ok((out, data_tables))
}

/// `setval`s for the sequences the migrations used.
fn sequence_sql(client: &mut Client, out: &mut String) -> Result<(), ImportError> {
    // Identity sequences are named after their column in the baseline, so they are found through it.
    let sequences = client
        .query(
            "SELECT s.schemaname::text, s.sequencename::text, s.last_value,
                    tn.nspname::text, tc.relname::text, a.attname::text
               FROM pg_sequences s
               JOIN pg_namespace n ON n.nspname = s.schemaname
               JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = s.sequencename
               LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'i'
                    AND d.refclassid = 'pg_class'::regclass
               LEFT JOIN pg_class tc ON tc.oid = d.refobjid
               LEFT JOIN pg_namespace tn ON tn.oid = tc.relnamespace
               LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
              WHERE s.last_value IS NOT NULL
              ORDER BY 1, 2",
            &[],
        )
        .map_err(|e| db(&e))?;
    for r in &sequences {
        let last: i64 = r.get(2);
        let target = match (
            r.get::<_, Option<String>>(3),
            r.get::<_, Option<String>>(4),
            r.get::<_, Option<String>>(5),
        ) {
            (Some(schema), Some(table), Some(column)) => format!(
                "pg_get_serial_sequence({}, {})",
                literal(&qualified(&ObjectName::new(schema, table))),
                literal(&column)
            ),
            _ => literal(&qualified(&ObjectName::new(
                r.get::<_, String>(0),
                r.get::<_, String>(1),
            ))),
        };
        let _ = write!(out, "\nSELECT setval({target}, {last});\n");
    }
    Ok(())
}
