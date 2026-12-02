//! The `diesel-kit` command line. It runs inside the user's project, so it has the schema compiled in:
//!
//! ```no_run
//! // src/bin/diesel-kit.rs
//! fn main() -> std::process::ExitCode {
//!     diesel_kit::cli::run(|| diesel_kit::schema! { table t { id: integer().primary_key() } })
//! }
//! ```
//!
//! `cargo run --bin diesel-kit -- --help`. Commands, `diesel-kit.toml` and exit codes: `docs/cli.md`.

use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use clap::{Parser, Subcommand};
use postgres::{Client, NoTls};
use serde::Deserialize;

use crate::Model;
use crate::check;
use crate::drizzle::{self, ImportError};
use crate::generate::{
    self, AlwaysCreate, GenerateError, RenameAnswer, RenameRequest, RenameResolver,
};
use crate::migrate::{self, MigrateError};
use crate::pull::{self, PullError};
use crate::push::{self, PushError};
use crate::schema_rs::SchemaRsOptions;

/// Success.
pub const EXIT_OK: u8 = 0;
/// The command failed: database, file, invalid schema, a migration that did not apply.
pub const EXIT_FAILED: u8 = 1;
/// Bad arguments or configuration (a missing database URL included).
pub const EXIT_USAGE: u8 = 2;
/// `check` found failures.
pub const EXIT_CHECK: u8 = 3;
/// A decision is needed and nobody could be asked (non-interactive), or the user said no: an ambiguous rename, a
/// push that loses data, a push to a database with migrations.
pub const EXIT_DECISION: u8 = 4;

const AFTER_HELP: &str = "\
Examples:
  diesel-kit generate add_invoices     write migrations/<NNNN>_add_invoices and src/schema.rs
  diesel-kit migrate                   apply pending migrations to $DATABASE_URL
  diesel-kit push                      sync a development database, no migration
  diesel-kit check --target            CI gate; also verifies the applied files of $DATABASE_URL
  diesel-kit pull                      start from an existing database
  diesel-kit import-drizzle            continue a Drizzle project

Configuration: diesel-kit.toml next to Cargo.toml (all keys optional). Exit codes: 0 ok, 1 failed, 2 usage or
configuration, 3 check failed, 4 a decision is needed (non-interactive or declined).";

#[derive(Parser)]
#[command(name = "diesel-kit", version, about = "Schema-as-code migrations for Diesel", after_help = AFTER_HELP)]
struct Cli {
    /// The configuration file (default: ./diesel-kit.toml, if it exists).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Never ask: a needed decision is an error (exit 4). On when CI is set or stdin is not a terminal.
    #[arg(long, global = true)]
    non_interactive: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Diff the schema against the last snapshot, write the migration, and write schema.rs.
    #[command(after_help = "Example:\n  diesel-kit generate add_invoices")]
    Generate {
        /// The migration name (`Add invoices` becomes `add_invoices`).
        name: String,
        /// Never rename: every ambiguous pair is a create plus a drop.
        #[arg(long)]
        no_renames: bool,
    },
    /// Write Diesel's schema.rs from the schema (offline).
    SchemaRs,
    /// Apply the pending migrations.
    Migrate,
    /// List applied and pending migrations (read only).
    Status,
    /// Make the database match the schema without writing a migration (development).
    #[command(after_help = "Examples:\n  diesel-kit push\n  diesel-kit push --yes --force")]
    Push {
        /// Apply changes that lose data (dropped tables and columns, type changes) without asking.
        #[arg(long)]
        yes: bool,
        /// Push even if the database has migrations applied.
        #[arg(long)]
        force: bool,
        /// Never rename: every ambiguous pair is a create plus a drop.
        #[arg(long)]
        no_renames: bool,
    },
    /// Read an existing database into the schema file and a baseline migration.
    #[command(
        after_help = "Examples:\n  diesel-kit pull\n  diesel-kit pull --schema public --schema billing"
    )]
    Pull {
        /// Only these schemas (repeat it); default: every user schema.
        #[arg(long = "schema")]
        schemas: Vec<String>,
    },
    /// CI gate: the schema, the migrations and (with --target) the database agree.
    Check {
        /// Also verify the applied migrations of the database (read only).
        #[arg(long)]
        target: bool,
    },
    /// Remove the newest migration, if it was never applied.
    #[command(after_help = "Example:\n  diesel-kit drop 0007_add_invoices")]
    Drop {
        /// The migration folder name.
        name: String,
    },
    /// Record a migration as applied without running it (a baseline on a database that already has it).
    #[command(after_help = "Example:\n  diesel-kit mark-applied 0000_pull")]
    MarkApplied {
        /// The migration folder name.
        name: String,
    },
    /// Continue a Drizzle project: replay its migrations, check the database against them, write the schema file and
    /// a baseline, and record the baseline as applied.
    #[command(
        after_help = "Examples:\n  diesel-kit import-drizzle\n  diesel-kit import-drizzle --no-record"
    )]
    ImportDrizzle {
        /// Only these schemas (repeat it); default: every user schema.
        #[arg(long = "schema")]
        schemas: Vec<String>,
        /// Check the database but do not record the baseline as applied.
        #[arg(long)]
        no_record: bool,
    },
}

/// `diesel-kit.toml`. Every key is optional; relative paths are relative to the file's folder.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Config {
    migrations: PathBuf,
    schema_rs: PathBuf,
    rust_enums: bool,
    schema_file: PathBuf,
    drizzle_dir: PathBuf,
    database_url_env: String,
    scratch_url_env: Option<String>,
    lock_timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            migrations: "migrations".into(),
            schema_rs: "src/schema.rs".into(),
            rust_enums: true,
            schema_file: "src/schema_def.rs".into(),
            drizzle_dir: "drizzle".into(),
            database_url_env: "DATABASE_URL".into(),
            scratch_url_env: None,
            lock_timeout_ms: 5000,
        }
    }
}

/// Runs the command line on the process arguments, with the schema `schema` returns (it is only called by the commands
/// that need it, so `pull` works before the schema exists). Prints to stdout and stderr; asks on stdin when it is a
/// terminal and neither `--non-interactive` nor `CI` is set.
pub fn run(schema: impl Fn() -> Model) -> ExitCode {
    let ci = std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0");
    let interactive = std::io::stdin().is_terminal() && !ci;
    let code = run_with(
        std::env::args_os(),
        &schema,
        &|name| std::env::var(name).ok(),
        interactive,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    ExitCode::from(code)
}

/// [`run`] with explicit arguments, environment variables (`env(name)`), streams and interactivity
/// (`--non-interactive` still turns it off). Returns the exit code.
pub fn run_with<I, T>(
    args: I,
    schema: &dyn Fn() -> Model,
    env: &dyn Fn(&str) -> Option<String>,
    interactive: bool,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            let text = e.render().to_string();
            let _ = if e.use_stderr() {
                write!(err, "{text}")
            } else {
                write!(out, "{text}")
            };
            return if e.use_stderr() { EXIT_USAGE } else { EXIT_OK };
        }
    };
    let mut ctx = Ctx {
        env,
        interactive: interactive && !cli.non_interactive,
        input,
        out,
        err,
    };
    let result = load_config(cli.config.as_deref())
        .and_then(|(config, base)| ctx.command(cli.command, &config, &base, schema));
    match result {
        Ok(code) => code,
        Err(Fail(code, message)) => {
            let _ = writeln!(ctx.err, "error: {message}");
            code
        }
    }
}

/// An exit code and the message printed for it.
struct Fail(u8, String);

fn failed(e: impl std::fmt::Display) -> Fail {
    Fail(EXIT_FAILED, e.to_string())
}

fn load_config(path: Option<&Path>) -> Result<(Config, PathBuf), Fail> {
    let (path, required) = match path {
        Some(p) => (p.to_owned(), true),
        None => (PathBuf::from("diesel-kit.toml"), false),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => {
            return Ok((Config::default(), PathBuf::from(".")));
        }
        Err(e) => return Err(Fail(EXIT_USAGE, format!("{}: {e}", path.display()))),
    };
    let config: Config =
        toml::from_str(&text).map_err(|e| Fail(EXIT_USAGE, format!("{}: {e}", path.display())))?;
    let base = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_owned);
    Ok((config, base))
}

struct Ctx<'a> {
    env: &'a dyn Fn(&str) -> Option<String>,
    interactive: bool,
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
}

/// Asks on the terminal; remembers when the user gave no usable answer so nothing is written.
struct Prompt<'c, 'a> {
    ctx: &'c mut Ctx<'a>,
    aborted: bool,
}

impl RenameResolver for Prompt<'_, '_> {
    fn resolve(&mut self, r: &RenameRequest<'_>) -> RenameAnswer {
        if self.aborted {
            return RenameAnswer::Create;
        }
        let what = r
            .scope
            .map_or_else(|| r.created.to_owned(), |s| format!("{s}.{}", r.created));
        let _ = writeln!(self.ctx.err, "{} {what} is new. Is it:", r.kind);
        let _ = writeln!(
            self.ctx.err,
            "  0) a new {} (the others are dropped)",
            r.kind
        );
        for (i, c) in r.candidates.iter().enumerate() {
            let _ = writeln!(self.ctx.err, "  {}) {c} renamed", i + 1);
        }
        loop {
            let _ = write!(self.ctx.err, "> ");
            let _ = self.ctx.err.flush();
            let mut line = String::new();
            if self.ctx.input.read_line(&mut line).unwrap_or(0) == 0 {
                self.aborted = true;
                return RenameAnswer::Create;
            }
            match line.trim().parse::<usize>() {
                Ok(0) => return RenameAnswer::Create,
                Ok(n) if n <= r.candidates.len() => return RenameAnswer::RenameFrom(n - 1),
                _ => {}
            }
        }
    }
}

impl Ctx<'_> {
    fn confirm(&mut self, question: &str) -> bool {
        let _ = write!(self.err, "{question} [y/N] ");
        let _ = self.err.flush();
        let mut line = String::new();
        self.input.read_line(&mut line).unwrap_or(0) > 0 && matches!(line.trim(), "y" | "Y" | "yes")
    }

    fn connect(&self, var: &str) -> Result<Client, Fail> {
        // Never print the URL or the parser's message about it: either may hold the password.
        let url = (self.env)(var).ok_or_else(|| {
            Fail(
                EXIT_USAGE,
                format!("set {var} to the database URL (or database_url_env in diesel-kit.toml)"),
            )
        })?;
        let config = postgres::Config::from_str(&url).map_err(|_| {
            Fail(
                EXIT_USAGE,
                format!("{var} is not a valid PostgreSQL connection string"),
            )
        })?;
        config.connect(NoTls).map_err(|e| {
            let reason = e
                .as_db_error()
                .map_or_else(|| e.to_string(), |d| d.message().to_owned());
            failed(format!("cannot connect to the database in {var}: {reason}"))
        })
    }

    fn scratch(&self, config: &Config) -> Result<(postgres::Config, String), Fail> {
        let var = config
            .scratch_url_env
            .clone()
            .unwrap_or_else(|| config.database_url_env.clone());
        let url = (self.env)(&var).ok_or_else(|| {
            Fail(
                EXIT_USAGE,
                format!(
                    "set {var} to a server where diesel-kit may create scratch databases (scratch_url_env)"
                ),
            )
        })?;
        let parsed = postgres::Config::from_str(&url).map_err(|_| {
            Fail(
                EXIT_USAGE,
                format!("{var} is not a valid PostgreSQL connection string"),
            )
        })?;
        Ok((parsed, var))
    }

    #[allow(clippy::too_many_lines, reason = "one arm per command")]
    fn command(
        &mut self,
        command: Command,
        config: &Config,
        base: &Path,
        schema: &dyn Fn() -> Model,
    ) -> Result<u8, Fail> {
        let migrations = base.join(&config.migrations);
        let db_var = config.database_url_env.as_str();
        let lock_timeout = Duration::from_millis(config.lock_timeout_ms);
        match command {
            Command::Generate { name, no_renames } => {
                let model = schema();
                let latest = generate::latest_snapshot(&migrations).map_err(failed)?;
                let prev = latest.as_ref().map(|l| &l.snapshot);
                let planned = if no_renames {
                    generate::plan(prev, &model, Some(&mut AlwaysCreate))
                } else if self.interactive {
                    let mut prompt = Prompt {
                        ctx: self,
                        aborted: false,
                    };
                    let planned = generate::plan(prev, &model, Some(&mut prompt));
                    if prompt.aborted {
                        return Err(Fail(EXIT_DECISION, "no answer: nothing written".into()));
                    }
                    planned
                } else {
                    generate::plan(prev, &model, None)
                };
                match planned {
                    Ok(Some(m)) => {
                        let path =
                            generate::write_migration(&migrations, &name, &m).map_err(failed)?;
                        let _ = writeln!(self.out, "wrote {}", path.display());
                        for f in &m.lint.unacknowledged {
                            let _ = writeln!(
                                self.err,
                                "warning: line {}: {}: {}",
                                f.line, f.rule, f.message
                            );
                        }
                    }
                    Ok(None) => {
                        let _ = writeln!(self.out, "nothing changed: no migration written");
                    }
                    Err(GenerateError::AmbiguousRenames(a)) => {
                        let list: Vec<String> = a
                            .iter()
                            .map(|r| {
                                format!(
                                    "{} {} (from {})",
                                    r.kind,
                                    r.created,
                                    r.candidates.join(" or ")
                                )
                            })
                            .collect();
                        return Err(Fail(
                            EXIT_DECISION,
                            format!(
                                "ambiguous renames, say which with renamed_from in the schema or pass --no-renames: {}",
                                list.join("; ")
                            ),
                        ));
                    }
                    Err(e) => return Err(failed(e)),
                }
                self.write_schema_rs(config, base, &model)?;
                Ok(EXIT_OK)
            }
            Command::SchemaRs => {
                self.write_schema_rs(config, base, &schema())?;
                Ok(EXIT_OK)
            }
            Command::Migrate => {
                let mut client = self.connect(db_var)?;
                let report =
                    migrate::migrate(&mut client, &migrations, &migrate::Options { lock_timeout })
                        .map_err(failed)?;
                if report.applied.is_empty() {
                    let _ = writeln!(self.out, "nothing to apply");
                }
                for a in &report.applied {
                    let _ = writeln!(
                        self.out,
                        "applied {} ({} ms)",
                        a.name,
                        a.duration.as_millis()
                    );
                }
                Ok(EXIT_OK)
            }
            Command::Status => {
                let mut client = self.connect(db_var)?;
                let status = migrate::status(&mut client, &migrations).map_err(failed)?;
                for name in &status.applied {
                    let _ = writeln!(self.out, "applied  {name}");
                }
                for name in &status.pending {
                    let _ = writeln!(self.out, "pending  {name}");
                }
                Ok(EXIT_OK)
            }
            Command::Push {
                yes,
                force,
                no_renames,
            } => {
                let model = schema();
                let (scratch, _) = self.scratch(config)?;
                let mut client = self.connect(db_var)?;
                let mut options = push::Options::default().force(force).allow_destructive(yes);
                options.lock_timeout = lock_timeout;
                loop {
                    let result = if no_renames {
                        push::push(
                            &mut client,
                            &scratch,
                            &model,
                            Some(&mut AlwaysCreate),
                            &options,
                        )
                    } else if self.interactive {
                        let mut prompt = Prompt {
                            ctx: self,
                            aborted: false,
                        };
                        let r =
                            push::push(&mut client, &scratch, &model, Some(&mut prompt), &options);
                        if prompt.aborted {
                            return Err(Fail(EXIT_DECISION, "no answer: nothing pushed".into()));
                        }
                        r
                    } else {
                        push::push(&mut client, &scratch, &model, None, &options)
                    };
                    match result {
                        Ok(None) => {
                            let _ = writeln!(self.out, "the database already matches the schema");
                            return Ok(EXIT_OK);
                        }
                        Ok(Some(p)) => {
                            let _ = writeln!(self.out, "pushed {} change(s)", p.changes.len());
                            return Ok(EXIT_OK);
                        }
                        Err(PushError::Destructive { statements, .. }) if self.interactive => {
                            let _ = writeln!(self.err, "this push loses data:");
                            for s in &statements {
                                let _ = writeln!(self.err, "  {s}");
                            }
                            if !self.confirm("Apply it?") {
                                return Err(Fail(EXIT_DECISION, "nothing pushed".into()));
                            }
                            options.allow_destructive = true;
                        }
                        Err(e @ PushError::Destructive { .. }) => {
                            return Err(Fail(
                                EXIT_DECISION,
                                format!("{e}\n(pass --yes to apply it)"),
                            ));
                        }
                        Err(e @ PushError::HasMigrations { .. }) => {
                            return Err(Fail(EXIT_DECISION, format!("{e} (--force)")));
                        }
                        Err(PushError::Generate(GenerateError::AmbiguousRenames(a))) => {
                            let list: Vec<String> = a
                                .iter()
                                .map(|r| format!("{} {}", r.kind, r.created))
                                .collect();
                            return Err(Fail(
                                EXIT_DECISION,
                                format!(
                                    "ambiguous renames, use renamed_from or --no-renames: {}",
                                    list.join(", ")
                                ),
                            ));
                        }
                        Err(e) => return Err(failed(e)),
                    }
                }
            }
            Command::Pull { schemas } => {
                let mut client = self.connect(db_var)?;
                let schema_file = base.join(&config.schema_file);
                let pulled = pull::pull(
                    &mut client,
                    &schema_file,
                    &migrations,
                    &pull::Options::default().schemas(schemas),
                )
                .map_err(|e| match e {
                    PullError::SchemaFileExists(_) | PullError::HasHistory(_) => {
                        Fail(EXIT_USAGE, e.to_string())
                    }
                    e => failed(e),
                })?;
                let _ = writeln!(
                    self.out,
                    "wrote {} and {}\nnext: add the module to your crate, point src/bin/diesel-kit.rs at its \
                     schema(), and on this database run `diesel-kit mark-applied {}`",
                    pulled.schema_file.display(),
                    pulled.baseline.display(),
                    pull::BASELINE_FOLDER
                );
                Ok(EXIT_OK)
            }
            Command::Check { target } => {
                let model = schema();
                let (scratch, _) = self.scratch(config)?;
                let mut target_client = if target {
                    Some(self.connect(db_var)?)
                } else {
                    None
                };
                let report = check::check(
                    &scratch,
                    &migrations,
                    &model,
                    target_client.as_mut(),
                    &check::Options {
                        migrate: migrate::Options { lock_timeout },
                    },
                )
                .map_err(failed)?;
                for note in &report.notes {
                    let _ = writeln!(self.err, "note: {note}");
                }
                for f in &report.failures {
                    let _ = writeln!(self.out, "{f}");
                }
                if report.is_ok() {
                    let _ = writeln!(self.out, "ok");
                    Ok(EXIT_OK)
                } else {
                    Ok(EXIT_CHECK)
                }
            }
            Command::Drop { name } => {
                let mut client = if (self.env)(db_var).is_some() {
                    Some(self.connect(db_var)?)
                } else {
                    let _ = writeln!(
                        self.err,
                        "warning: {db_var} is not set, so nothing checks that {name} was never applied"
                    );
                    None
                };
                migrate::drop_migration(&migrations, &name, client.as_mut()).map_err(
                    |e| match e {
                        MigrateError::NotFound { .. } | MigrateError::NotLatest { .. } => {
                            Fail(EXIT_USAGE, e.to_string())
                        }
                        e => failed(e),
                    },
                )?;
                let _ = writeln!(self.out, "dropped {name}");
                Ok(EXIT_OK)
            }
            Command::MarkApplied { name } => {
                let mut client = self.connect(db_var)?;
                migrate::mark_applied(&mut client, &migrations, &name).map_err(failed)?;
                let _ = writeln!(self.out, "recorded {name} as applied");
                Ok(EXIT_OK)
            }
            Command::ImportDrizzle { schemas, no_record } => {
                let (scratch, _) = self.scratch(config)?;
                let mut live = if (self.env)(db_var).is_some() {
                    Some(self.connect(db_var)?)
                } else {
                    let _ = writeln!(
                        self.err,
                        "warning: {db_var} is not set: the database is neither checked nor recorded"
                    );
                    None
                };
                let imported = drizzle::import_drizzle(
                    base.join(&config.drizzle_dir),
                    &scratch,
                    live.as_mut(),
                    base.join(&config.schema_file),
                    &migrations,
                    &drizzle::Options::default()
                        .schemas(schemas)
                        .record(!no_record),
                )
                .map_err(|e| match e {
                    ImportError::Pull(
                        PullError::SchemaFileExists(_) | PullError::HasHistory(_),
                    )
                    | ImportError::Journal(_) => Fail(EXIT_USAGE, e.to_string()),
                    e => failed(e),
                })?;
                for tag in &imported.edited {
                    let _ = writeln!(
                        self.err,
                        "warning: Drizzle migration {tag} changed after it was applied (the database still matches)"
                    );
                }
                let _ = writeln!(
                    self.out,
                    "replayed {} Drizzle migrations; wrote {} and {}",
                    imported.migrations.len(),
                    imported.schema_file.display(),
                    imported.baseline.display()
                );
                if !imported.data_tables.is_empty() {
                    let _ = writeln!(
                        self.out,
                        "the baseline inserts the rows the migrations left in: {}",
                        imported.data_tables.join(", ")
                    );
                }
                if imported.recorded {
                    let _ = writeln!(self.out, "recorded {} as applied", drizzle::BASELINE_FOLDER);
                }
                let _ = writeln!(
                    self.out,
                    "next: add the module to your crate and point src/bin/diesel-kit.rs at its schema()"
                );
                Ok(EXIT_OK)
            }
        }
    }

    fn write_schema_rs(&mut self, config: &Config, base: &Path, model: &Model) -> Result<(), Fail> {
        let out = model
            .schema_rs(&SchemaRsOptions::default().rust_enums(config.rust_enums))
            .map_err(failed)?;
        let path = base.join(&config.schema_rs);
        if std::fs::read_to_string(&path).is_ok_and(|old| old == out.source) {
            return Ok(());
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| failed(format!("{}: {e}", parent.display())))?;
        }
        std::fs::write(&path, &out.source)
            .map_err(|e| failed(format!("{}: {e}", path.display())))?;
        let _ = writeln!(self.out, "wrote {}", path.display());
        if let Some(feature) = out.column_feature.cargo_feature() {
            let _ = writeln!(
                self.err,
                "note: enable the `{feature}` feature of diesel ({} columns)",
                out.max_columns
            );
        }
        Ok(())
    }
}
