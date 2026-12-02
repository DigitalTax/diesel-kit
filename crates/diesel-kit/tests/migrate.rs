//! `migrate` against a real PostgreSQL: one test per property of `docs/migrate.md`.
//!
//! Runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`;
//! every test creates its own database.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use diesel_kit::migrate::{LOCK_KEY, MigrateError, Options, drop_migration, migrate, status};
use postgres::{Client, NoTls};

struct Db {
    admin_url: String,
    url: String,
    name: String,
    dir: PathBuf,
}

static N: AtomicUsize = AtomicUsize::new(0);

fn db() -> Option<Db> {
    let Some(container) = std::env::var("DIESEL_KIT_PG_CONTAINER")
        .ok()
        .filter(|c| !c.is_empty())
    else {
        eprintln!(
            "skipped: set DIESEL_KIT_PG_CONTAINER to a running postgres container publishing 5432"
        );
        return None;
    };
    let out = Command::new("docker")
        .args(["port", &container, "5432/tcp"])
        .output()
        .unwrap();
    let ports = String::from_utf8_lossy(&out.stdout).into_owned();
    let port = ports
        .lines()
        .next()
        .and_then(|l| l.rsplit(':').next())
        .unwrap_or_else(|| panic!("{container} does not publish 5432"))
        .trim()
        .to_owned();
    let name = format!(
        "dk_migrate_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    let admin_url = format!("host=127.0.0.1 port={port} user=postgres dbname=postgres");
    Client::connect(&admin_url, NoTls)
        .unwrap()
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let dir = std::env::temp_dir().join(format!("diesel-kit-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    Some(Db {
        url: format!("host=127.0.0.1 port={port} user=postgres dbname={name}"),
        admin_url,
        name,
        dir,
    })
}

impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Ok(mut c) = Client::connect(&self.admin_url, NoTls) {
            let _ = c.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ));
        }
    }
}

impl Db {
    fn client(&self) -> Client {
        Client::connect(&self.url, NoTls).unwrap()
    }

    fn write(&self, name: &str, sql: &str) {
        let d = self.dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("migration.sql"), sql).unwrap();
    }

    fn applied(&self) -> Vec<String> {
        self.client()
            .query(
                "SELECT name FROM diesel_kit.migrations ORDER BY applied_at, name",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    fn exists(&self, table: &str) -> bool {
        self.client()
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
            .unwrap()
            .get(0)
    }
}

fn run(db: &Db) -> Result<Vec<String>, MigrateError> {
    run_with(db, &db.dir, &Options::default())
}

fn run_with(db: &Db, dir: &Path, o: &Options) -> Result<Vec<String>, MigrateError> {
    migrate(&mut db.client(), dir, o).map(|r| r.applied.into_iter().map(|a| a.name).collect())
}

#[test]
fn applies_all_in_folder_order_and_records_name_hash_and_duration() {
    let Some(db) = db() else { return };
    db.write("0002_b", "INSERT INTO a VALUES (2);");
    db.write(
        "0001_a",
        "CREATE TABLE a (n int);\nINSERT INTO a VALUES (1);",
    );
    db.write("0010_c", "INSERT INTO a VALUES (10);");
    assert_eq!(run(&db).unwrap(), ["0001_a", "0002_b", "0010_c"]);
    let rows = db
        .client()
        .query("SELECT name, sha256, duration_ms, applied_at IS NOT NULL FROM diesel_kit.migrations ORDER BY name", &[])
        .unwrap();
    assert_eq!(rows.len(), 3);
    let sha: String = rows[0].get(1);
    assert_eq!(sha.len(), 64);
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(rows[0].get::<_, i64>(2) >= 0);
    assert!(rows[0].get::<_, bool>(3));
    let n: i64 = db
        .client()
        .query_one("SELECT count(*) FROM a", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 3);
}

#[test]
fn rerun_is_a_no_op() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    assert_eq!(run(&db).unwrap().len(), 1);
    assert!(run(&db).unwrap().is_empty());
    assert_eq!(db.applied(), ["0001_a"]);
}

#[test]
fn older_migration_merged_later_is_applied_by_name() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write("0003_c", "CREATE TABLE c (n int);");
    run(&db).unwrap();
    db.write("0002_b", "CREATE TABLE b (n int);");
    let s = status(&mut db.client(), &db.dir).unwrap();
    assert_eq!(s.pending, ["0002_b"]);
    assert_eq!(s.applied, ["0001_a", "0003_c"]);
    assert_eq!(run(&db).unwrap(), ["0002_b"]);
    assert!(db.exists("b"));
}

#[test]
fn status_reads_without_creating_anything() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    let s = status(&mut db.client(), &db.dir).unwrap();
    assert_eq!(s.pending, ["0001_a"]);
    assert!(s.applied.is_empty());
    assert!(!db.exists("diesel_kit.migrations"));
    assert!(!db.exists("a"));
}

#[test]
fn edited_applied_file_is_an_error_and_nothing_is_applied() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    run(&db).unwrap();
    db.write("0001_a", "CREATE TABLE a (n int, extra int);");
    db.write("0002_b", "CREATE TABLE b (n int);");
    let err = run(&db).unwrap_err();
    assert_eq!(
        err,
        MigrateError::Edited {
            name: "0001_a".into()
        }
    );
    assert!(err.to_string().contains("0001_a"));
    assert!(!db.exists("b"));
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(matches!(
        status(&mut db.client(), &db.dir),
        Err(MigrateError::Edited { .. })
    ));
}

#[test]
fn applied_migration_missing_on_disk_is_an_error_and_nothing_is_applied() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    run(&db).unwrap();
    std::fs::remove_dir_all(db.dir.join("0001_a")).unwrap();
    db.write("0002_b", "CREATE TABLE b (n int);");
    assert_eq!(
        run(&db).unwrap_err(),
        MigrateError::Missing {
            name: "0001_a".into()
        }
    );
    assert!(!db.exists("b"));
}

#[test]
fn two_concurrent_runners_apply_each_migration_once() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    // slow enough that the second runner reaches the lock while the first holds it
    db.write("0002_b", "SELECT pg_sleep(1);\nINSERT INTO a VALUES (1);");
    db.write("0003_c", "INSERT INTO a VALUES (2);");
    let results: Vec<_> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..2).map(|_| s.spawn(|| run(&db))).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut counts: Vec<usize> = results.iter().map(|r| r.as_ref().unwrap().len()).collect();
    counts.sort_unstable();
    assert_eq!(counts, [0, 3], "{results:?}");
    assert_eq!(db.applied().len(), 3);
    let n: i64 = db
        .client()
        .query_one("SELECT count(*) FROM a", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 2);
}

#[test]
fn lock_is_released_after_an_error() {
    let Some(db) = db() else { return };
    db.write("0001_a", "SELECT nope();");
    assert!(run(&db).is_err());
    let free: bool = db
        .client()
        .query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK_KEY])
        .unwrap()
        .get(0);
    assert!(free);
}

#[test]
fn failing_migration_rolls_back_database_and_table_and_keeps_earlier_ones() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write(
        "0002_bad",
        "CREATE TABLE b (n int);\nINSERT INTO a VALUES (1);\nSELECT 1/0;",
    );
    db.write("0003_c", "CREATE TABLE c (n int);");
    let err = run(&db).unwrap_err();
    match &err {
        MigrateError::Db {
            migration,
            sqlstate,
            ..
        } => {
            assert_eq!(migration.as_deref(), Some("0002_bad"));
            assert_eq!(sqlstate.as_deref(), Some("22012"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(db.exists("a"));
    assert!(!db.exists("b"));
    assert!(!db.exists("c"));
    let n: i64 = db
        .client()
        .query_one("SELECT count(*) FROM a", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
    // fixing the file and running again finishes the job
    db.write("0002_bad", "CREATE TABLE b (n int);");
    assert_eq!(run(&db).unwrap(), ["0002_bad", "0003_c"]);
}

#[test]
fn no_transaction_migration_can_create_an_index_concurrently() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write(
        "0002_idx",
        "\n-- diesel-kit: no-transaction\nCREATE INDEX CONCURRENTLY IF NOT EXISTS a_n_idx ON a (n);\nSELECT 'a;b';",
    );
    assert_eq!(run(&db).unwrap(), ["0001_a", "0002_idx"]);
    assert!(db.exists("a_n_idx"));
    assert_eq!(db.applied(), ["0001_a", "0002_idx"]);
    // the same statement inside a transaction is rejected by PostgreSQL, and rolls back
    db.write("0003_tx", "CREATE INDEX CONCURRENTLY a_n_idx2 ON a (n);");
    assert!(matches!(run(&db), Err(MigrateError::Db { .. })));
    assert!(!db.exists("a_n_idx2"));
}

#[test]
fn failing_no_transaction_migration_is_reported_as_partially_applied_without_a_row() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write(
        "0002_half",
        "-- diesel-kit: no-transaction\nCREATE TABLE half (n int);\nSELECT 1/0;",
    );
    match run(&db).unwrap_err() {
        MigrateError::PartiallyApplied { name, .. } => assert_eq!(name, "0002_half"),
        e => panic!("{e:?}"),
    }
    assert!(db.exists("half"));
    assert_eq!(db.applied(), ["0001_a"]);
    // the lock_timeout of the session was restored
    let lt: String = db
        .client()
        .query_one("SHOW lock_timeout", &[])
        .unwrap()
        .get(0);
    assert_eq!(lt, "0");
}

#[test]
fn lock_timeout_fails_fast_and_leaves_the_table_consistent() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    run(&db).unwrap();
    db.write("0002_alter", "ALTER TABLE a ADD COLUMN m int;");
    db.write("0003_c", "CREATE TABLE c (n int);");
    // a third connection holds a lock on `a`
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS SHARE MODE")
        .unwrap();
    let options = Options {
        lock_timeout: Duration::from_millis(300),
    };
    let start = std::time::Instant::now();
    let err = run_with(&db, &db.dir, &options).unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(5));
    match err {
        MigrateError::Db {
            migration,
            sqlstate,
            ..
        } => {
            assert_eq!(migration.as_deref(), Some("0002_alter"));
            assert_eq!(sqlstate.as_deref(), Some("55P03"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(!db.exists("c"));
    holder.batch_execute("ROLLBACK").unwrap();
    assert_eq!(run(&db).unwrap(), ["0002_alter", "0003_c"]);
}

#[test]
fn lock_timeout_also_applies_without_a_transaction() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    run(&db).unwrap();
    db.write(
        "0002_idx",
        "-- diesel-kit: no-transaction\nALTER TABLE a ADD COLUMN m int;",
    );
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS SHARE MODE")
        .unwrap();
    let options = Options {
        lock_timeout: Duration::from_millis(300),
    };
    match run_with(&db, &db.dir, &options).unwrap_err() {
        MigrateError::PartiallyApplied { sqlstate, .. } => {
            assert_eq!(sqlstate.as_deref(), Some("55P03"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(db.applied(), ["0001_a"]);
}

#[test]
fn transaction_control_statements_are_rejected_but_savepoints_and_lookalikes_are_not() {
    let Some(db) = db() else { return };
    for bad in [
        "BEGIN",
        "start transaction",
        "COMMIT",
        "end",
        "ROLLBACK",
        "abort",
        "PREPARE TRANSACTION 'x'",
        "COMMIT PREPARED 'x'",
        "ROLLBACK PREPARED 'x'",
    ] {
        db.write("0001_a", &format!("SELECT 1;\n{bad};"));
        assert_eq!(
            run(&db).unwrap_err(),
            MigrateError::TransactionControl {
                name: "0001_a".into(),
                line: 2
            },
            "{bad}"
        );
    }
    db.write(
        "0001_a",
        "SAVEPOINT s;\nSELECT 'BEGIN;COMMIT';\nROLLBACK TO SAVEPOINT s;\nRELEASE s;\n\
         DO $$ BEGIN PERFORM 1; END $$;\nPREPARE p AS SELECT 1;\nSELECT 1 AS \"commit\";",
    );
    assert_eq!(run(&db).unwrap(), ["0001_a"]);
}

#[test]
fn caller_session_settings_survive_a_run() {
    let Some(db) = db() else { return };
    db.write(
        "0001_a",
        "SET work_mem = '64MB';\nSET statement_timeout = 1234;",
    );
    db.write("0002_b", "CREATE TABLE b ();");
    let mut c = db.client();
    c.batch_execute("SET application_name = 'mine'; SET lock_timeout = '7s'")
        .unwrap();
    migrate(&mut c, &db.dir, &Options::default()).unwrap();
    let show = |c: &mut Client, s: &str| -> String {
        c.query_one(&format!("SHOW {s}"), &[]).unwrap().get(0)
    };
    assert_eq!(show(&mut c, "application_name"), "mine");
    assert_eq!(show(&mut c, "lock_timeout"), "7s");
    assert_eq!(show(&mut c, "statement_timeout"), "0");
    assert_ne!(show(&mut c, "work_mem"), "64MB");
}

#[test]
fn drop_refuses_an_applied_migration_and_drops_an_unapplied_one() {
    let Some(db) = db() else { return };
    // no table yet: nothing is applied
    db.write("0001_a", "CREATE TABLE a (n int);");
    drop_migration(&db.dir, "0001_a", Some(&mut db.client())).unwrap();
    assert!(!db.dir.join("0001_a").exists());
    assert!(!db.exists("diesel_kit.migrations"));

    db.write("0001_a", "CREATE TABLE a (n int);");
    run(&db).unwrap();
    let r = drop_migration(&db.dir, "0001_a", Some(&mut db.client()));
    assert!(
        matches!(r, Err(MigrateError::AlreadyApplied { .. })),
        "{r:?}"
    );
    assert!(db.dir.join("0001_a/migration.sql").is_file());

    db.write("0002_b", "INSERT INTO a VALUES (1);");
    drop_migration(&db.dir, "0002_b", Some(&mut db.client())).unwrap();
    assert!(!db.dir.join("0002_b").exists());
    assert_eq!(run(&db).unwrap(), Vec::<String>::new());
    assert_eq!(db.applied(), ["0001_a"]);
}

#[test]
fn drop_waits_for_a_running_migrate_and_releases_the_lock() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    let mut holder = db.client();
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .unwrap();
    let dir = db.dir.clone();
    let url = db.url.clone();
    let dropper = std::thread::spawn(move || {
        drop_migration(
            &dir,
            "0001_a",
            Some(&mut Client::connect(&url, NoTls).unwrap()),
        )
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(db.dir.join("0001_a").exists(), "deleted without the lock");
    // the holder applies it meanwhile, as a concurrent migrate would
    holder
        .batch_execute(
            "CREATE SCHEMA diesel_kit; CREATE TABLE diesel_kit.migrations (name text PRIMARY KEY, sha256 text NOT NULL, \
             applied_at timestamptz NOT NULL DEFAULT now(), duration_ms bigint NOT NULL); \
             INSERT INTO diesel_kit.migrations VALUES ('0001_a', 'x', now(), 0)",
        )
        .unwrap();
    holder
        .execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
        .unwrap();
    let r = dropper.join().unwrap();
    assert!(
        matches!(r, Err(MigrateError::AlreadyApplied { .. })),
        "{r:?}"
    );
    assert!(db.dir.join("0001_a").exists());
    let held: bool = db
        .client()
        .query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK_KEY])
        .unwrap()
        .get(0);
    assert!(held, "lock not released");
}
