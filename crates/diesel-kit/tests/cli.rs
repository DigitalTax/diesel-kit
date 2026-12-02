//! The command line (`docs/cli.md`) through `cli::run_with`: arguments, configuration, exit codes, prompts, and no
//! secrets in the output. The PostgreSQL test runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres container
//! publishing 5432, trust auth for `postgres`>`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use diesel_kit::cli::{EXIT_CHECK, EXIT_DECISION, EXIT_FAILED, EXIT_OK, EXIT_USAGE, run_with};
use diesel_kit::{Model, schema};
use postgres::{Client, NoTls};

static N: AtomicUsize = AtomicUsize::new(0);

struct Project {
    dir: PathBuf,
    env: BTreeMap<String, String>,
}

impl Project {
    fn new(config: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "diesel-kit-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("diesel-kit.toml"), config).unwrap();
        Self {
            dir,
            env: BTreeMap::new(),
        }
    }

    /// Runs `args` (after the binary name and `--config`), feeding `input` when interactive.
    fn run(
        &self,
        schema: &dyn Fn() -> Model,
        args: &[&str],
        interactive: bool,
        input: &str,
    ) -> (u8, String, String) {
        let config = self.dir.join("diesel-kit.toml");
        let mut command_line = vec!["diesel-kit", "--config", config.to_str().unwrap()];
        command_line.extend_from_slice(args);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let env = |name: &str| self.env.get(name).cloned();
        let code = run_with(
            command_line,
            schema,
            &env,
            interactive,
            &mut input.as_bytes(),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn folders(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join("migrations"))
            .map(|r| {
                r.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.join(p)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn people() -> Model {
    schema! { table people { id: integer().primary_key(), full_name: text() } }
}

/// `full_name` dropped and `name` added: ambiguous without `renamed_from`.
fn people_renamed() -> Model {
    schema! { table people { id: integer().primary_key(), name: text() } }
}

#[test]
fn help_lists_every_command_with_examples_and_bad_usage_is_exit_2() {
    let p = Project::new("");
    let (code, out, _) = p.run(&Model::new, &["--help"], false, "");
    assert_eq!(code, EXIT_OK);
    for cmd in [
        "generate",
        "schema-rs",
        "migrate",
        "status",
        "push",
        "pull",
        "check",
        "drop",
        "mark-applied",
        "import-drizzle",
    ] {
        assert!(out.contains(cmd), "{cmd} missing from:\n{out}");
    }
    assert!(out.contains("Examples:"));
    let (code, _, err) = p.run(&Model::new, &["frobnicate"], false, "");
    assert_eq!(code, EXIT_USAGE, "{err}");
    let (code, _, _) = p.run(&Model::new, &["generate"], false, "");
    assert_eq!(code, EXIT_USAGE);
}

#[test]
fn defaults_work_without_a_config_file_and_unknown_keys_are_rejected() {
    let p = Project::new("migrations = \"db/migrations\"\nschema_rs = \"src/db/schema.rs\"\n");
    let (code, out, err) = p.run(&people, &["generate", "init"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    assert!(
        p.path("db/migrations/0001_init/migration.sql").is_file(),
        "{out}"
    );
    assert!(p.path("src/db/schema.rs").is_file());
    // a missing default config is fine; a missing --config file is not
    let (code, _, err) = run_bare(&["--config", "/nonexistent/diesel-kit.toml", "schema-rs"]);
    assert_eq!(code, EXIT_USAGE, "{err}");
    let bad = Project::new("migration = \"typo\"\n");
    let (code, _, err) = bad.run(&people, &["schema-rs"], false, "");
    assert_eq!(code, EXIT_USAGE);
    assert!(err.contains("unknown field"), "{err}");
}

fn run_bare(args: &[&str]) -> (u8, String, String) {
    let mut command_line = vec!["diesel-kit"];
    command_line.extend_from_slice(args);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(
        command_line,
        &Model::new,
        &|_| None,
        false,
        &mut "".as_bytes(),
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn generate_writes_the_migration_and_schema_rs_then_nothing() {
    let p = Project::new("");
    let (code, out, err) = p.run(&people, &["generate", "Initial schema"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    assert_eq!(p.folders(), ["0001_initial_schema"]);
    let schema_rs = std::fs::read_to_string(p.path("src/schema.rs")).unwrap();
    assert!(schema_rs.contains("people (id)"), "{schema_rs}");
    assert!(out.contains("0001_initial_schema"), "{out}");
    let (code, out, _) = p.run(&people, &["generate", "again"], false, "");
    assert_eq!(code, EXIT_OK);
    assert!(out.contains("nothing changed"), "{out}");
    assert_eq!(p.folders(), ["0001_initial_schema"]);
}

#[test]
fn an_ambiguous_rename_is_asked_or_refused_never_guessed() {
    let p = Project::new("");
    p.run(&people, &["generate", "init"], false, "");
    // non-interactive: exit 4, nothing written
    let (code, _, err) = p.run(&people_renamed, &["generate", "rename"], false, "");
    assert_eq!(code, EXIT_DECISION, "{err}");
    assert!(err.contains("column name"), "{err}");
    assert_eq!(p.folders(), ["0001_init"]);
    // --non-interactive wins over a terminal
    let (code, _, _) = p.run(
        &people_renamed,
        &["--non-interactive", "generate", "rename"],
        true,
        "1\n",
    );
    assert_eq!(code, EXIT_DECISION);
    // no answer (EOF): exit 4, nothing written
    let (code, _, err) = p.run(&people_renamed, &["generate", "rename"], true, "");
    assert_eq!(code, EXIT_DECISION, "{err}");
    assert_eq!(p.folders(), ["0001_init"]);
    // a bad answer is asked again; 1 = renamed from full_name
    let (code, _, err) = p.run(&people_renamed, &["generate", "rename"], true, "x\n9\n1\n");
    assert_eq!(code, EXIT_OK, "{err}");
    let sql = std::fs::read_to_string(p.path("migrations/0002_rename/migration.sql")).unwrap();
    assert!(sql.contains("RENAME COLUMN"), "{sql}");
}

#[test]
fn no_renames_creates_and_drops() {
    let p = Project::new("");
    p.run(&people, &["generate", "init"], false, "");
    let (code, _, err) = p.run(
        &people_renamed,
        &["generate", "replace", "--no-renames"],
        false,
        "",
    );
    assert_eq!(code, EXIT_OK, "{err}");
    let sql = std::fs::read_to_string(p.path("migrations/0002_replace/migration.sql")).unwrap();
    assert!(
        sql.contains("DROP COLUMN") && sql.contains("ADD COLUMN"),
        "{sql}"
    );
    // the drop is reported as a dangerous statement
    assert!(err.contains("ban-drop-column"), "{err}");
}

#[test]
fn database_commands_need_the_url_and_never_print_it() {
    let mut p = Project::new("database_url_env = \"MY_DB\"\n");
    let (code, _, err) = p.run(&people, &["migrate"], false, "");
    assert_eq!(code, EXIT_USAGE);
    assert!(err.contains("MY_DB"), "{err}");
    // nothing listens on port 1: the error names the variable, never the URL or its password
    p.env.insert(
        "MY_DB".into(),
        "postgres://admin:hunter2secret@127.0.0.1:1/app".into(),
    );
    for cmd in [
        &["migrate"][..],
        &["status"],
        &["push"],
        &["pull"],
        &["mark-applied", "x"],
    ] {
        let (code, out, err) = p.run(&people, cmd, false, "");
        assert_eq!(code, EXIT_FAILED, "{cmd:?}: {err}");
        assert!(err.contains("MY_DB"), "{err}");
        assert!(
            !format!("{out}{err}").contains("hunter2"),
            "{cmd:?}: {out}{err}"
        );
    }
    p.env.insert(
        "MY_DB".into(),
        "postgres://admin:hunter2secret@[not a host".into(),
    );
    let (code, out, err) = p.run(&people, &["migrate"], false, "");
    assert_eq!(code, EXIT_USAGE, "{err}");
    assert!(!format!("{out}{err}").contains("hunter2"), "{out}{err}");
}

#[test]
fn import_drizzle_without_a_project_is_a_usage_error() {
    let mut p = Project::new("drizzle_dir = \"nowhere\"\nscratch_url_env = \"SCRATCH\"\n");
    // the journal is read before any connection; no DATABASE_URL: warned, nothing checked or recorded
    p.env
        .insert("SCRATCH".into(), "host=127.0.0.1 port=1".into());
    let (code, _, err) = p.run(&Model::new, &["import-drizzle"], false, "");
    assert_eq!(code, EXIT_USAGE, "{err}");
    assert!(err.contains("DATABASE_URL is not set"), "{err}");
    assert!(err.contains("_journal.json"), "{err}");
}

#[test]
fn drop_without_a_database_warns_and_refuses_what_it_must() {
    let p = Project::new("");
    p.run(&people, &["generate", "init"], false, "");
    p.run(
        &people_renamed,
        &["generate", "two", "--no-renames"],
        false,
        "",
    );
    let (code, _, _) = p.run(&people, &["drop", "0001_init"], false, "");
    assert_eq!(code, EXIT_USAGE);
    let (code, out, err) = p.run(&people, &["drop", "0002_two"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    assert!(
        err.contains("warning") && out.contains("dropped 0002_two"),
        "{out}{err}"
    );
    assert_eq!(p.folders(), ["0001_init"]);
}

fn pg_url() -> Option<String> {
    let container = std::env::var("DIESEL_KIT_PG_CONTAINER")
        .ok()
        .filter(|c| !c.is_empty())?;
    let out = Command::new("docker")
        .args(["port", &container, "5432/tcp"])
        .output()
        .unwrap();
    let ports = String::from_utf8_lossy(&out.stdout).into_owned();
    let port = ports
        .lines()
        .next()
        .and_then(|l| l.rsplit(':').next())
        .unwrap()
        .trim()
        .to_owned();
    Some(format!(
        "host=127.0.0.1 port={port} user=postgres dbname=postgres"
    ))
}

struct Db {
    admin: Client,
    name: String,
    url: String,
}

impl Db {
    fn new(server: &str) -> Self {
        let name = format!(
            "dk_cli_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        let mut admin = Client::connect(server, NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .unwrap();
        let url = server.replace("dbname=postgres", &format!("dbname={name}"));
        Self { admin, name, url }
    }

    fn client(&self) -> Client {
        Client::connect(&self.url, NoTls).unwrap()
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.admin.batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ));
    }
}

#[test]
fn every_database_command_end_to_end() {
    let Some(server) = pg_url() else {
        eprintln!("skipped: set DIESEL_KIT_PG_CONTAINER");
        return;
    };
    let dev = Db::new(&server);
    let mut p = Project::new("scratch_url_env = \"SCRATCH\"\n");
    p.env.insert("DATABASE_URL".into(), dev.url.clone());
    p.env.insert("SCRATCH".into(), server.clone());

    // push to a fresh database, idempotent; losing data needs --yes
    assert_eq!(p.run(&people, &["push"], false, "").0, EXIT_OK);
    let (code, out, _) = p.run(&people, &["push"], false, "");
    assert_eq!(
        (code, out.trim()),
        (EXIT_OK, "the database already matches the schema")
    );
    let (code, _, err) = p.run(&people_renamed, &["push", "--no-renames"], false, "");
    assert_eq!(code, EXIT_DECISION, "{err}");
    assert!(err.contains("DROP COLUMN"), "{err}");
    // interactive: declined, then accepted
    let (code, _, _) = p.run(&people_renamed, &["push", "--no-renames"], true, "n\n");
    assert_eq!(code, EXIT_DECISION);
    let (code, _, err) = p.run(&people_renamed, &["push", "--no-renames"], true, "y\n");
    assert_eq!(code, EXIT_OK, "{err}");

    // migrations: a separate database
    let prod = Db::new(&server);
    p.env.insert("DATABASE_URL".into(), prod.url.clone());
    assert_eq!(p.run(&people, &["generate", "init"], false, "").0, EXIT_OK);
    let (code, out, _) = p.run(&people, &["status"], false, "");
    assert_eq!((code, out.trim()), (EXIT_OK, "pending  0001_init"));
    let (code, out, err) = p.run(&people, &["migrate"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    assert!(out.starts_with("applied 0001_init"), "{out}");
    let (code, out, _) = p.run(&people, &["check", "--target"], false, "");
    assert_eq!((code, out.trim()), (EXIT_OK, "ok"));
    // the schema moved on without a migration: check fails with exit 3
    let (code, out, _) = p.run(&people_renamed, &["check"], false, "");
    assert_eq!(code, EXIT_CHECK);
    assert!(out.contains("schema-not-generated"), "{out}");
    // push refuses a database with migrations
    let (code, _, err) = p.run(&people_renamed, &["push", "--no-renames"], false, "");
    assert_eq!(code, EXIT_DECISION, "{err}");
    // drop checks the database
    let (code, _, err) = p.run(&people, &["drop", "0001_init"], false, "");
    assert_eq!(code, EXIT_FAILED, "{err}");
    assert!(err.contains("already recorded"), "{err}");

    // pull from the dev database into a new project, then mark the baseline applied there
    let mut fresh = Project::new("");
    fresh.env.insert("DATABASE_URL".into(), dev.url.clone());
    let (code, out, err) = fresh.run(&Model::new, &["pull"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    assert!(out.contains("mark-applied 0000_pull"), "{out}");
    let source = std::fs::read_to_string(fresh.path("src/schema_def.rs")).unwrap();
    assert!(source.contains("table people"), "{source}");
    assert_eq!(fresh.run(&Model::new, &["pull"], false, "").0, EXIT_USAGE);
    let (code, _, err) = fresh.run(&Model::new, &["mark-applied", "0000_pull"], false, "");
    assert_eq!(code, EXIT_OK, "{err}");
    let n: i64 = dev
        .client()
        .query_one("SELECT count(*) FROM diesel_kit.migrations", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 1);
}
