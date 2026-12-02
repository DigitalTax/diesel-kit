//! `import_drizzle` (`docs/import-drizzle.md`) against a real PostgreSQL. Runs only with
//! `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`.
//!
//! The "real" database is built the way Drizzle's migrator does it: every file in journal order, then a row per
//! migration in `drizzle.__drizzle_migrations` (sha256 of the file, `created_at` = the journal's `when`).
//! `DIESEL_KIT_DRIZZLE_PROJECT=<path to a drizzle/ folder>` also imports that project (not run in CI).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use diesel_kit::drizzle::{self, ImportError, Options, import_drizzle};
use diesel_kit::{catalog, generate, migrate};
use postgres::{Client, Config, NoTls};
use sha2::{Digest, Sha256};

static N: AtomicUsize = AtomicUsize::new(0);

fn server() -> Option<Config> {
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
    let mut config = Config::new();
    config
        .host("127.0.0.1")
        .port(port.parse().unwrap())
        .user("postgres")
        .dbname("postgres");
    Some(config)
}

struct Db {
    admin: Client,
    name: String,
    client: Client,
}

fn db(config: &Config) -> Db {
    let name = format!(
        "dk_imptest_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    let mut admin = config.connect(NoTls).unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE \"{name}\""))
        .unwrap();
    let client = config.clone().dbname(&name).connect(NoTls).unwrap();
    Db {
        admin,
        name,
        client,
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = self.admin.batch_execute(&format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        ));
    }
}

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "diesel-kit-import-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// (tag, when, sql). The second one is hand-written (Drizzle wrote no snapshot for it).
const MIGRATIONS: [(&str, i64, &str); 3] = [
    (
        "0000_init",
        1_700_000_000_000,
        "CREATE TYPE \"public\".\"status\" AS ENUM('draft', 'paid');--> statement-breakpoint
CREATE TABLE \"countries\" (
\t\"code\" char(2) PRIMARY KEY NOT NULL,
\t\"name\" text NOT NULL
);
--> statement-breakpoint
CREATE TABLE \"invoices\" (
\t\"id\" integer PRIMARY KEY GENERATED ALWAYS AS IDENTITY (sequence name \"invoices_id_seq\" INCREMENT BY 1 MINVALUE 1 MAXVALUE 2147483647 START WITH 1 CACHE 1),
\t\"country\" char(2) NOT NULL,
\t\"status\" \"status\" DEFAULT 'draft' NOT NULL,
\t\"total\" numeric(12, 2) DEFAULT '0' NOT NULL,
\t\"updated_at\" timestamp with time zone DEFAULT now() NOT NULL
);
--> statement-breakpoint
ALTER TABLE \"invoices\" ADD CONSTRAINT \"invoices_country_countries_code_fk\" FOREIGN KEY (\"country\") REFERENCES \"public\".\"countries\"(\"code\") ON DELETE no action ON UPDATE no action;",
    ),
    (
        "0001_seed_and_trigger",
        1_700_000_100_000,
        "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at := now(); RETURN NEW; END $$;
CREATE TRIGGER invoices_touch BEFORE UPDATE ON invoices FOR EACH ROW EXECUTE FUNCTION touch();
CREATE TABLE notes (id serial PRIMARY KEY, body text NOT NULL, parent integer REFERENCES notes (id));
INSERT INTO countries VALUES ('ES', 'España'), ('PT', 'Portugal $dk$ ''quoted''');
INSERT INTO notes (body) VALUES ('root');
INSERT INTO notes (body, parent) VALUES ('child', 1);
INSERT INTO invoices (country, total) VALUES ('ES', 10.5);
DELETE FROM invoices;",
    ),
    (
        "0002_rls",
        1_700_000_200_000,
        "ALTER TABLE \"invoices\" ENABLE ROW LEVEL SECURITY;--> statement-breakpoint
CREATE INDEX \"invoices_status_idx\" ON \"invoices\" USING btree (\"status\") WHERE \"status\" = 'draft';",
    ),
];

fn write_project(dir: &Path, migrations: &[(&str, i64, &str)]) {
    std::fs::create_dir_all(dir.join("meta")).unwrap();
    let entries: Vec<String> = migrations
        .iter()
        .enumerate()
        .map(|(i, (tag, when, _))| {
            format!(r#"{{"idx":{i},"version":"7","when":{when},"tag":"{tag}","breakpoints":true}}"#)
        })
        .collect();
    std::fs::write(
        dir.join("meta/_journal.json"),
        format!(
            r#"{{"version":"7","dialect":"postgresql","entries":[{}]}}"#,
            entries.join(",")
        ),
    )
    .unwrap();
    for (tag, _, sql) in migrations {
        std::fs::write(dir.join(format!("{tag}.sql")), sql).unwrap();
    }
}

/// What Drizzle's migrator leaves: the files applied, one row each.
fn drizzle_migrate(client: &mut Client, migrations: &[(&str, i64, &str)]) {
    client
        .batch_execute(
            "CREATE SCHEMA drizzle; CREATE TABLE drizzle.__drizzle_migrations (id SERIAL PRIMARY KEY, hash text NOT NULL, created_at bigint)",
        )
        .unwrap();
    for (_, when, sql) in migrations {
        client.batch_execute(sql).unwrap();
        let hash = Sha256::digest(sql.as_bytes())
            .iter()
            .fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
        client
            .execute(
                "INSERT INTO drizzle.__drizzle_migrations (hash, created_at) VALUES ($1, $2)",
                &[&hash, when],
            )
            .unwrap();
    }
}

/// The catalog without diesel-kit's and Drizzle's own tables. Sequences are compared apart (by name and value): a
/// `serial` column's sequence is standalone in the baseline, as `pull` documents.
fn dump(client: &mut Client) -> Vec<String> {
    let mut v: Vec<String> = catalog::dump_keyed(client)
        .unwrap()
        .into_iter()
        .filter(|(k, l)| {
            !catalog::is_drift(l)
                && !l.starts_with("sequence ")
                && !k.contains(" drizzle")
                && k != "schema drizzle"
        })
        .map(|(_, l)| l)
        .collect();
    v.sort();
    v
}

fn rows(client: &mut Client, sql: &str) -> Vec<String> {
    client
        .query(sql, &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// Imports `drizzle_dir` against `live`, then checks the contract: nothing to generate, nothing to migrate, and a
/// fresh database migrated from the baseline has the same catalog and data as `live`.
fn import_and_verify(config: &Config, drizzle_dir: &Path, live: &mut Db) -> drizzle::Imported {
    let project = temp("project");
    let schema_file = project.join("src/schema_def.rs");
    let migrations = project.join("migrations");
    let imported = import_drizzle(
        drizzle_dir,
        config,
        Some(&mut live.client),
        &schema_file,
        &migrations,
        &Options::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(imported.recorded);
    assert!(
        std::fs::read_to_string(&schema_file)
            .unwrap()
            .contains("schema!")
    );
    // generate has nothing to do, migrate nothing pending
    let latest = generate::latest_snapshot(&migrations).unwrap().unwrap();
    assert_eq!(latest.folder, drizzle::BASELINE_FOLDER);
    assert!(
        generate::plan(Some(&latest.snapshot), &imported.model, None)
            .unwrap()
            .is_none()
    );
    let status = migrate::status(&mut live.client, &migrations).unwrap();
    assert_eq!(status.pending, Vec::<String>::new());
    assert_eq!(status.applied, [drizzle::BASELINE_FOLDER]);
    // a fresh database gets the same schema and the migrations' data from the baseline
    let mut fresh = db(config);
    migrate::migrate(&mut fresh.client, &migrations, &migrate::Options::default()).unwrap();
    let (a, b) = (dump(&mut live.client), dump(&mut fresh.client));
    let only_live: Vec<_> = a.iter().filter(|l| !b.contains(l)).collect();
    let only_fresh: Vec<_> = b.iter().filter(|l| !a.contains(l)).collect();
    assert!(
        only_live.is_empty() && only_fresh.is_empty(),
        "only live: {only_live:#?}\nonly fresh: {only_fresh:#?}"
    );
    for table in &imported.data_tables {
        // Volatile defaults (gen_random_uuid(), now()) differ between two replays: compare without those columns.
        let q = format!(
            "SELECT coalesce(json_agg(r ORDER BY r::text)::text, '') FROM (
               SELECT to_jsonb(t) - ARRAY(SELECT column_name::text FROM information_schema.columns
                                          WHERE format('%s.%s', table_schema, table_name) = '{table}'
                                            AND column_default ~ '(random|now|clock_timestamp|uuid)')
                 AS r FROM {table} t) x"
        );
        assert_eq!(
            rows(&mut live.client, &q),
            rows(&mut fresh.client, &q),
            "{table}"
        );
    }
    let seq = "SELECT format('%s.%s=%s', schemaname, sequencename, last_value) FROM pg_sequences \
               WHERE schemaname <> 'drizzle' ORDER BY 1";
    assert_eq!(rows(&mut live.client, seq), rows(&mut fresh.client, seq));
    let _ = std::fs::remove_dir_all(&project);
    imported
}

#[test]
fn a_drizzle_project_with_hand_written_sql_and_data_continues_without_changes() {
    let Some(config) = server() else { return };
    let dir = temp("drizzle");
    write_project(&dir, &MIGRATIONS);
    let mut live = db(&config);
    drizzle_migrate(&mut live.client, &MIGRATIONS);
    let imported = import_and_verify(&config, &dir, &mut live);
    assert_eq!(imported.migrations.len(), 3);
    assert_eq!(imported.data_tables, ["public.countries", "public.notes"]);
    assert!(imported.edited.is_empty());
    // the trigger, the function and RLS came from the hand-written migrations
    assert!(imported.model.tables.iter().any(|t| t.rls_enabled));
    assert!(
        imported.model.objects.len() >= 2,
        "{:?}",
        imported.model.objects
    );
}

#[test]
fn refuses_unapplied_migrations_drift_and_broken_replays_and_writes_nothing() {
    let Some(config) = server() else { return };
    let dir = temp("drizzle");
    write_project(&dir, &MIGRATIONS);
    let run = |live: &mut Db, dir: &Path| {
        let project = temp("project");
        let r = import_drizzle(
            dir,
            &config,
            Some(&mut live.client),
            project.join("schema_def.rs"),
            project.join("migrations"),
            &Options::default(),
        );
        assert!(!project.join("migrations").exists() && !project.join("schema_def.rs").exists());
        r
    };

    // the last Drizzle migration was never applied
    let mut behind = db(&config);
    drizzle_migrate(&mut behind.client, &MIGRATIONS[..2]);
    let r = run(&mut behind, &dir);
    assert!(
        matches!(&r, Err(ImportError::NotApplied(p)) if p == &["0002_rls"]),
        "{r:?}"
    );

    // changed outside the migrations
    let mut drifted = db(&config);
    drizzle_migrate(&mut drifted.client, &MIGRATIONS);
    drifted
        .client
        .batch_execute("ALTER TABLE invoices ADD COLUMN hotfix text")
        .unwrap();
    let r = run(&mut drifted, &dir);
    let Err(ImportError::Drift { changes }) = &r else {
        panic!("{r:?}")
    };
    assert!(changes.iter().any(|c| c.contains("hotfix")), "{changes:?}");

    // a migration that does not run on an empty database
    let broken = temp("broken");
    let mut bad = MIGRATIONS.to_vec();
    bad.push((
        "0003_bad",
        1_700_000_300_000,
        "ALTER TABLE nowhere ADD COLUMN x int;",
    ));
    write_project(&broken, &bad);
    let project = temp("project");
    let r = import_drizzle(
        &broken,
        &config,
        None,
        project.join("schema_def.rs"),
        project.join("migrations"),
        &Options::default(),
    );
    assert!(
        matches!(&r, Err(ImportError::Replay { migration, .. }) if migration == "0003_bad"),
        "{r:?}"
    );
}

#[test]
fn an_edited_applied_migration_is_reported_and_offline_import_records_nothing() {
    let Some(config) = server() else { return };
    let dir = temp("drizzle");
    let mut live = db(&config);
    drizzle_migrate(&mut live.client, &MIGRATIONS);
    // same effect, different bytes
    let mut edited = MIGRATIONS.to_vec();
    edited[2].2 = "ALTER TABLE \"invoices\" ENABLE ROW LEVEL SECURITY;--> statement-breakpoint\n\
                   -- reformatted\nCREATE INDEX \"invoices_status_idx\" ON \"invoices\" USING btree (\"status\") WHERE \"status\" = 'draft';";
    write_project(&dir, &edited);
    let imported = import_and_verify(&config, &dir, &mut live);
    assert_eq!(imported.edited, ["0002_rls"]);

    let project = temp("project");
    let offline = import_drizzle(
        &dir,
        &config,
        None,
        project.join("schema_def.rs"),
        project.join("migrations"),
        &Options::default(),
    )
    .unwrap();
    assert!(!offline.recorded);
}

#[test]
fn a_real_project_from_disk() {
    let Some(config) = server() else { return };
    let Some(path) = std::env::var_os("DIESEL_KIT_DRIZZLE_PROJECT") else {
        eprintln!("skipped: set DIESEL_KIT_DRIZZLE_PROJECT to a drizzle/ folder");
        return;
    };
    let dir = PathBuf::from(path);
    let journal: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("meta/_journal.json")).unwrap())
            .unwrap();
    let files: Vec<(String, i64, String)> = journal["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let tag = e["tag"].as_str().unwrap().to_owned();
            let sql = std::fs::read_to_string(dir.join(format!("{tag}.sql"))).unwrap();
            (tag, e["when"].as_i64().unwrap(), sql)
        })
        .collect();
    let borrowed: Vec<(&str, i64, &str)> = files
        .iter()
        .map(|(t, w, s)| (t.as_str(), *w, s.as_str()))
        .collect();
    let mut live = db(&config);
    drizzle_migrate(&mut live.client, &borrowed);
    let imported = import_and_verify(&config, &dir, &mut live);
    eprintln!(
        "imported {} migrations: {} tables, data in {:?}",
        imported.migrations.len(),
        imported.model.tables.len(),
        imported.data_tables
    );
}
