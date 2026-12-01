//! Issue #7 (`migrate`) attacked from the contract (`docs/migrate.md`, `docs/lint.md`, `docs/generate.md`): pending by
//! name and numeric order, the hash check, the advisory lock, one transaction per migration, the `no-transaction`
//! opt-out, `lock_timeout`, a read-only `status`, and hostile names, files and SQL.
//!
//! Runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`;
//! every test creates its own database (advisory locks are per database, so tests do not see each other's lock).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use diesel_kit::lint::lint_sql;
use diesel_kit::migrate::{LOCK_KEY, MigrateError, Options, migrate, status};
use postgres::{Client, NoTls};

// ---- harness (same connection scheme as tests/migrate.rs) ----------------------------------------------------------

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
        "dk_madv_{}_{}",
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
        self.write_bytes(name, sql.as_bytes());
    }

    fn write_bytes(&self, name: &str, sql: &[u8]) {
        let d = self.dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("migration.sql"), sql).unwrap();
    }

    /// Rows of the table, by name (empty when the table does not exist).
    fn rows(&self) -> Vec<(String, String, i64)> {
        let mut c = self.client();
        let exists: bool = c
            .query_one(
                "SELECT to_regclass('diesel_kit.migrations') IS NOT NULL",
                &[],
            )
            .unwrap()
            .get(0);
        if !exists {
            return Vec::new();
        }
        c.query(
            "SELECT name, sha256, duration_ms FROM diesel_kit.migrations ORDER BY name",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
    }

    fn applied(&self) -> Vec<String> {
        self.rows().into_iter().map(|r| r.0).collect()
    }

    fn exists(&self, rel: &str) -> bool {
        self.client()
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&rel])
            .unwrap()
            .get(0)
    }

    fn schema_exists(&self) -> bool {
        self.client()
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'diesel_kit')",
                &[],
            )
            .unwrap()
            .get(0)
    }

    /// Whether some session holds `LOCK_KEY` (checked from a fresh session with `pg_try_advisory_lock`).
    fn lock_held(&self) -> bool {
        let mut c = self.client();
        let got: bool = c
            .query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK_KEY])
            .unwrap()
            .get(0);
        if got {
            c.execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
                .unwrap();
        }
        !got
    }

    fn sha_of(&self, bytes: &[u8]) -> String {
        self.client()
            .query_one("SELECT encode(sha256($1::bytea), 'hex')", &[&bytes])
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

fn show(c: &mut Client, setting: &str) -> String {
    c.query_one(&format!("SHOW {setting}"), &[]).unwrap().get(0)
}

fn sqlstate(e: &MigrateError) -> Option<&str> {
    match e {
        MigrateError::Db { sqlstate, .. } | MigrateError::PartiallyApplied { sqlstate, .. } => {
            sqlstate.as_deref()
        }
        _ => None,
    }
}

/// Number prefix of a migration name, for numeric comparison without overflow.
fn numeric(name: &str) -> (usize, String) {
    let n = name.split('_').next().unwrap().trim_start_matches('0');
    (n.len(), n.to_owned())
}

/// Deterministic generator (xorshift), fixed seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// ---- pending and order -------------------------------------------------------------------------------------------

#[test]
fn folder_order_is_numeric_not_textual() {
    let Some(db) = db() else { return };
    // textually "10_b" < "9_a"; numerically 9 runs first, and 10 needs the table of 9
    db.write("9_a", "CREATE TABLE t (n int);");
    db.write("10_b", "ALTER TABLE t ADD COLUMN m int;");
    db.write("100_c", "ALTER TABLE t ADD COLUMN o int;");
    assert_eq!(
        status(&mut db.client(), &db.dir).unwrap().pending,
        ["9_a", "10_b", "100_c"]
    );
    assert_eq!(run(&db).unwrap(), ["9_a", "10_b", "100_c"]);
}

#[test]
fn leading_zeros_and_numbers_beyond_u64_sort_numerically() {
    let Some(db) = db() else { return };
    let names = [
        "123456789012345678901234567890_z",
        "0010_c",
        "2_b",
        "0001_a",
        "18446744073709551616_y",
        "000000000000000000000000000099_x",
    ];
    for n in names {
        db.write(n, "SELECT 1;");
    }
    let applied = run(&db).unwrap();
    assert_eq!(applied.len(), names.len());
    let nums: Vec<_> = applied.iter().map(|n| numeric(n)).collect();
    let mut sorted = nums.clone();
    sorted.sort();
    assert_eq!(nums, sorted, "{applied:?}");
}

#[test]
fn migrations_merged_into_gaps_are_applied_in_later_runs() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write("0005_e", "CREATE TABLE e ();");
    assert_eq!(run(&db).unwrap(), ["0001_a", "0005_e"]);
    db.write("0003_c", "CREATE TABLE c ();");
    db.write("0004_d", "CREATE TABLE d ();");
    db.write("0002_b", "CREATE TABLE b ();");
    db.write("0006_f", "CREATE TABLE f ();");
    assert_eq!(
        status(&mut db.client(), &db.dir).unwrap().pending,
        ["0002_b", "0003_c", "0004_d", "0006_f"]
    );
    assert_eq!(run(&db).unwrap(), ["0002_b", "0003_c", "0004_d", "0006_f"]);
    assert!(run(&db).unwrap().is_empty());
    assert_eq!(db.applied().len(), 6);
}

#[test]
fn duplicate_number_with_different_slugs_applies_both_once() {
    let Some(db) = db() else { return };
    db.write("0002_from_branch_b", "CREATE TABLE b ();");
    db.write("0002_from_branch_a", "CREATE TABLE a ();");
    let applied = run(&db).unwrap();
    let mut sorted = applied.clone();
    sorted.sort();
    assert_eq!(sorted, ["0002_from_branch_a", "0002_from_branch_b"]);
    assert!(run(&db).unwrap().is_empty());
    assert!(db.exists("a") && db.exists("b"));
}

#[test]
fn entries_that_are_not_migrations_are_ignored() {
    let Some(db) = db() else { return };
    let boom = "SELECT 1/0;";
    std::fs::write(db.dir.join("README.md"), boom).unwrap();
    std::fs::write(db.dir.join("0001_file.sql"), boom).unwrap();
    std::fs::write(db.dir.join("0002_plainfile"), boom).unwrap();
    db.write("abc_x", boom);
    db.write("_x", boom);
    db.write("0003_", boom);
    db.write("x0004_y", boom);
    db.write("-5_neg", boom);
    db.write("0x10_hex", boom);
    db.write("1e3_exp", boom);
    db.write("٣_arabic_digit", boom);
    db.write("0009_real", "CREATE TABLE real_one ();");
    assert_eq!(
        status(&mut db.client(), &db.dir).unwrap().pending,
        ["0009_real"]
    );
    assert_eq!(run(&db).unwrap(), ["0009_real"]);
    assert_eq!(db.applied(), ["0009_real"]);
}

#[test]
fn empty_and_comment_only_migrations_are_recorded_once() {
    let Some(db) = db() else { return };
    db.write("0001_empty", "");
    db.write("0002_blank", "\n\n   \r\n\t");
    db.write("0003_comments", "-- nothing here\n/* nor ; here */\n");
    db.write("0004_semis", ";;;");
    db.write("0005_no_tx_empty", "-- diesel-kit: no-transaction\n");
    assert_eq!(
        run(&db).unwrap(),
        [
            "0001_empty",
            "0002_blank",
            "0003_comments",
            "0004_semis",
            "0005_no_tx_empty"
        ]
    );
    assert!(run(&db).unwrap().is_empty());
    assert_eq!(db.applied().len(), 5);
}

#[test]
fn seeded_status_pending_matches_what_migrate_applies() {
    let Some(db) = db() else { return };
    let mut rng = Rng(0x00c0_ffee_d15e_a5e5);
    let mut names: Vec<String> = Vec::new();
    while names.len() < 25 {
        let n = format!(
            "{:0w$}_m{}",
            rng.next() % 5000,
            names.len(),
            w = usize::try_from(rng.next() % 5).unwrap()
        );
        names.push(n);
    }
    let partial = db.dir.join("partial");
    let full = db.dir.join("full");
    for (i, n) in names.iter().enumerate() {
        let sql = format!("CREATE TABLE t{i} ();");
        for (root, keep) in [(&partial, rng.next().is_multiple_of(2)), (&full, true)] {
            if keep {
                std::fs::create_dir_all(root.join(n)).unwrap();
                std::fs::write(root.join(n).join("migration.sql"), &sql).unwrap();
            }
        }
    }
    std::fs::create_dir_all(&partial).unwrap();
    let first = run_with(&db, &partial, &Options::default()).unwrap();
    let s = status(&mut db.client(), &full).unwrap();
    let mut applied_sorted = first.clone();
    applied_sorted.sort();
    assert_eq!(s.applied, applied_sorted);
    let second = run_with(&db, &full, &Options::default()).unwrap();
    assert_eq!(s.pending, second);
    assert_eq!(first.len() + second.len(), names.len());
    let nums: Vec<_> = second.iter().map(|n| numeric(n)).collect();
    let mut sorted = nums.clone();
    sorted.sort();
    assert_eq!(nums, sorted);
}

// ---- hash check --------------------------------------------------------------------------------------------------

#[test]
fn stored_sha256_is_lowercase_hex_of_the_exact_file_bytes() {
    let Some(db) = db() else { return };
    let bytes = "-- ñ 😀\r\nCREATE TABLE t ();\r\n".as_bytes();
    db.write_bytes("0001_t", bytes);
    run(&db).unwrap();
    let rows = db.rows();
    assert_eq!(rows[0].1, db.sha_of(bytes));
}

#[test]
fn bom_prefixed_migration_applies_and_its_hash_covers_the_bom() {
    let Some(db) = db() else { return };
    let bytes = "\u{feff}CREATE TABLE t ();\n".as_bytes();
    db.write_bytes("0001_t", bytes);
    let r = run(&db);
    // lint.md: "A leading UTF-8 BOM is ignored" (and has_no_transaction strips it); migrate sends it to PostgreSQL, 42601
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(db.rows()[0].1, db.sha_of(bytes));
}

#[test]
fn any_byte_change_to_an_applied_migration_is_edited_and_nothing_runs() {
    let Some(db) = db() else { return };
    let original = "CREATE TABLE a (n int);\n";
    for edit in [
        "CREATE TABLE a (n int); \n",        // trailing space
        "CREATE TABLE a (n int);",           // final newline removed
        "CREATE TABLE a (n int);\r\n",       // CRLF
        "\u{feff}CREATE TABLE a (n int);\n", // BOM
        "create table a (n int);\n",         // case
        "CREATE TABLE a (n int);\n-- c\n",   // comment
    ] {
        db.write("0001_a", original);
        db.write("0002_b", "CREATE TABLE b ();");
        if db.applied().is_empty() {
            run(&db).unwrap();
        }
        db.write("0003_pending", "CREATE TABLE pending ();");
        db.write("0001_a", edit);
        let before = db.rows();
        match run(&db) {
            Err(MigrateError::Edited { name }) => assert_eq!(name, "0001_a", "{edit:?}"),
            r => panic!("{edit:?}: {r:?}"),
        }
        assert!(matches!(
            status(&mut db.client(), &db.dir),
            Err(MigrateError::Edited { .. })
        ));
        assert_eq!(db.rows(), before, "{edit:?}");
        assert!(!db.exists("pending"), "{edit:?}");
        assert!(!db.lock_held());
        std::fs::remove_dir_all(db.dir.join("0003_pending")).unwrap();
    }
}

#[test]
fn rewriting_identical_bytes_is_not_an_edit() {
    let Some(db) = db() else { return };
    let sql = "CREATE TABLE a ();\n";
    db.write("0001_a", sql);
    run(&db).unwrap();
    std::fs::remove_dir_all(db.dir.join("0001_a")).unwrap();
    db.write("0001_a", sql);
    assert!(run(&db).unwrap().is_empty());
}

#[test]
fn editing_a_pending_migration_is_fine() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    db.write("0002_b", "CREATE TABLE b_wrong ();");
    db.write("0002_b", "CREATE TABLE b ();");
    assert_eq!(run(&db).unwrap(), ["0002_b"]);
    assert!(db.exists("b") && !db.exists("b_wrong"));
}

#[test]
fn renamed_applied_folder_is_missing_and_the_new_name_is_not_applied() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    std::fs::rename(db.dir.join("0001_a"), db.dir.join("0001_renamed")).unwrap();
    match run(&db) {
        Err(MigrateError::Missing { name }) => assert_eq!(name, "0001_a"),
        r => panic!("{r:?}"),
    }
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(!db.lock_held());
}

#[test]
fn tampered_hash_or_foreign_row_in_the_table_is_an_error_and_nothing_runs() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    db.write("0002_b", "CREATE TABLE b ();");
    let mut c = db.client();
    c.batch_execute("UPDATE diesel_kit.migrations SET sha256 = upper(sha256)")
        .unwrap();
    assert!(matches!(run(&db), Err(MigrateError::Edited { name }) if name == "0001_a"));
    c.batch_execute("UPDATE diesel_kit.migrations SET sha256 = repeat('0', 64)")
        .unwrap();
    assert!(matches!(run(&db), Err(MigrateError::Edited { name }) if name == "0001_a"));
    c.batch_execute("UPDATE diesel_kit.migrations SET sha256 = lower(sha256)")
        .unwrap();
    // restore the right hash, then add a row of a migration that never existed here
    let real = db.sha_of(b"CREATE TABLE a ();");
    c.execute("UPDATE diesel_kit.migrations SET sha256 = $1", &[&real])
        .unwrap();
    c.batch_execute(
        "INSERT INTO diesel_kit.migrations (name, sha256, duration_ms) VALUES ('ghost', 'x', 0)",
    )
    .unwrap();
    assert!(matches!(run(&db), Err(MigrateError::Missing { name }) if name == "ghost"));
    assert!(!db.exists("b"));
    assert!(!db.lock_held());
}

// ---- lock --------------------------------------------------------------------------------------------------------

#[test]
fn four_concurrent_runners_apply_each_migration_exactly_once() {
    let Some(db) = db() else { return };
    for i in 1..=6 {
        db.write(
            &format!("{i:04}_m"),
            &format!("SELECT pg_sleep(0.05); CREATE TABLE t{i} ();"),
        );
    }
    let reports: Vec<Vec<String>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4).map(|_| s.spawn(|| run(&db))).collect();
        hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect()
    });
    let mut all: Vec<String> = reports.into_iter().flatten().collect();
    all.sort();
    let expected: Vec<String> = (1..=6).map(|i| format!("{i:04}_m")).collect();
    assert_eq!(all, expected);
    assert_eq!(db.applied(), expected);
    assert!(!db.lock_held());
}

#[test]
fn external_lock_holder_makes_migrate_wait_even_with_a_short_session_lock_timeout() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    let mut holder = db.client();
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut c = db.client();
            c.batch_execute("SET lock_timeout = '100ms'").unwrap();
            let r = migrate(&mut c, &db.dir, &Options::default());
            let lt = show(&mut c, "lock_timeout");
            tx.send((r, lt)).unwrap();
        });
        // still waiting well past both the session (100ms) and the migration (5s default is irrelevant here) timeouts
        assert!(rx.recv_timeout(Duration::from_millis(1500)).is_err());
        assert!(!db.exists("a"));
        holder
            .execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
            .unwrap();
        let (r, lt) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(r.unwrap().applied.len(), 1);
        assert_eq!(lt, "100ms");
    });
    assert!(!db.lock_held());
}

#[test]
fn second_runner_waits_for_a_slow_migration_then_finds_nothing_pending() {
    let Some(db) = db() else { return };
    db.write("0001_slow", "SELECT pg_sleep(1); CREATE TABLE slow ();");
    let (a, b) = std::thread::scope(|s| {
        let first = s.spawn(|| run(&db));
        std::thread::sleep(Duration::from_millis(300));
        assert!(db.lock_held());
        let second = s.spawn(|| run(&db));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(a.unwrap(), ["0001_slow"]);
    assert!(b.unwrap().is_empty());
}

#[test]
fn lock_is_released_and_session_restored_after_every_error_kind() {
    let Some(db) = db() else { return };
    let mut c = db.client();
    c.batch_execute("SET lock_timeout = '1234ms'; SET search_path = public")
        .unwrap();
    let check = |c: &mut Client, what: &str| {
        assert!(!db.lock_held(), "{what}: lock still held");
        assert_eq!(show(c, "lock_timeout"), "1234ms", "{what}");
        let mine: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            mine, 0,
            "{what}: advisory lock kept by the migrating session"
        );
    };
    let fast = Options {
        lock_timeout: Duration::from_millis(200),
    };
    // Db
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write("0002_bad", "SELECT 1/0;");
    let e = migrate(&mut c, &db.dir, &fast).unwrap_err();
    assert_eq!(sqlstate(&e), Some("22012"));
    check(&mut c, "Db");
    // PartiallyApplied
    db.write("0002_bad", "-- diesel-kit: no-transaction\nSELECT 1/0;");
    assert!(matches!(
        migrate(&mut c, &db.dir, &fast),
        Err(MigrateError::PartiallyApplied { .. })
    ));
    check(&mut c, "PartiallyApplied");
    // 55P03, in a transaction and without one
    db.write("0002_bad", "ALTER TABLE a ADD COLUMN m int;");
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let e = migrate(&mut c, &db.dir, &fast).unwrap_err();
    assert_eq!(sqlstate(&e), Some("55P03"), "{e:?}");
    check(&mut c, "lock_timeout in transaction");
    db.write(
        "0002_bad",
        "-- diesel-kit: no-transaction\nALTER TABLE a ADD COLUMN m int;",
    );
    let e = migrate(&mut c, &db.dir, &fast).unwrap_err();
    assert_eq!(sqlstate(&e), Some("55P03"), "{e:?}");
    check(&mut c, "lock_timeout without transaction");
    holder.batch_execute("ROLLBACK").unwrap();
    // Edited
    db.write("0002_bad", "SELECT 1;");
    migrate(&mut c, &db.dir, &fast).unwrap();
    db.write("0002_bad", "SELECT 2;");
    assert!(matches!(
        migrate(&mut c, &db.dir, &fast),
        Err(MigrateError::Edited { .. })
    ));
    check(&mut c, "Edited");
    // Missing
    std::fs::remove_dir_all(db.dir.join("0002_bad")).unwrap();
    assert!(matches!(
        migrate(&mut c, &db.dir, &fast),
        Err(MigrateError::Missing { .. })
    ));
    check(&mut c, "Missing");
    // Io
    assert!(matches!(
        migrate(&mut c, db.dir.join("nope"), &fast),
        Err(MigrateError::Io(_))
    ));
    check(&mut c, "Io");
    assert_eq!(show(&mut c, "search_path"), "public");
}

// ---- transactions ------------------------------------------------------------------------------------------------

#[test]
fn failure_mid_migration_rolls_back_all_of_it_and_rerun_after_fix_applies_it() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write(
        "0002_b",
        "CREATE TABLE b (n int);\nINSERT INTO a VALUES (1);\nINSERT INTO b VALUES (1);\nSELECT 1/0;\nCREATE TABLE never ();",
    );
    db.write("0003_c", "CREATE TABLE c ();");
    match run(&db).unwrap_err() {
        MigrateError::Db {
            migration,
            sqlstate,
            ..
        } => {
            assert_eq!(migration.as_deref(), Some("0002_b"));
            assert_eq!(sqlstate.as_deref(), Some("22012"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(db.exists("a") && !db.exists("b") && !db.exists("never") && !db.exists("c"));
    let n: i64 = db
        .client()
        .query_one("SELECT count(*) FROM a", &[])
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
    db.write(
        "0002_b",
        "CREATE TABLE b (n int);\nINSERT INTO a VALUES (1);",
    );
    assert_eq!(run(&db).unwrap(), ["0002_b", "0003_c"]);
}

#[test]
fn migration_with_its_own_commit_then_failing_leaves_nothing_behind() {
    let Some(db) = db() else { return };
    db.write(
        "0001_a",
        "CREATE TABLE a ();\nCOMMIT;\nCREATE TABLE b ();\nSELECT 1/0;",
    );
    let r = run(&db);
    assert!(r.is_err(), "{r:?}");
    assert!(db.applied().is_empty());
    // contract: "a failure rolls back both" / "a failed migration leaves the database consistent"; the COMMIT inside the file ends the runner's transaction, so `a` survives without a row
    assert!(
        !db.exists("a"),
        "table a committed by the migration's own COMMIT"
    );
    assert!(!db.exists("b"));
}

#[test]
fn migration_with_its_own_rollback_is_not_recorded_as_applied_with_its_work_undone() {
    let Some(db) = db() else { return };
    db.write(
        "0001_a",
        "CREATE TABLE a ();\nROLLBACK;\nCREATE TABLE b ();",
    );
    let r = run(&db);
    // contract: the row is inserted in the same transaction as the SQL; an Ok with a row must mean all of it ran
    match r {
        Ok(applied) => {
            assert_eq!(applied, ["0001_a"]);
            assert!(
                db.exists("a"),
                "recorded as applied but CREATE TABLE a was rolled back by the file's ROLLBACK"
            );
        }
        Err(_) => assert!(db.applied().is_empty()),
    }
}

#[test]
fn begin_and_commit_inside_a_migration_are_rejected_before_anything_runs() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write(
        "0002_b",
        "CREATE TABLE b ();\nBEGIN;\nCREATE TABLE c ();\nCOMMIT;",
    );
    let r = run(&db).unwrap_err();
    assert_eq!(
        r,
        MigrateError::TransactionControl {
            name: "0002_b".into(),
            line: 2
        }
    );
    assert!(db.applied().is_empty() && !db.exists("a") && !db.exists("b"));
}

#[test]
fn folders_without_a_regular_migration_sql_are_errors() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    std::fs::create_dir_all(db.dir.join("0002_no_file")).unwrap();
    assert!(matches!(run(&db), Err(MigrateError::Io(m)) if m.contains("0002_no_file")));
    assert!(matches!(
        status(&mut db.client(), &db.dir),
        Err(MigrateError::Io(_))
    ));
    std::fs::remove_dir_all(db.dir.join("0002_no_file")).unwrap();
    std::fs::create_dir_all(db.dir.join("0002_dir/migration.sql")).unwrap();
    assert!(matches!(run(&db), Err(MigrateError::Io(_))));
    assert!(!db.exists("a"));
}

#[test]
fn set_search_path_in_a_migration_does_not_leak_into_the_next_or_the_caller() {
    let Some(db) = db() else { return };
    db.write("0001_s", "CREATE SCHEMA s;\nSET search_path = s;");
    db.write("0002_t", "CREATE TABLE t ();");
    let mut c = db.client();
    let before = show(&mut c, "search_path");
    migrate(&mut c, &db.dir, &Options::default()).unwrap();
    // each migration is its own script: the same files applied one per run put `t` in public
    assert!(
        db.exists("public.t"),
        "t was created in schema s: SET in 0001 leaked into 0002"
    );
    assert_eq!(
        show(&mut c, "search_path"),
        before,
        "caller's search_path changed"
    );
}

#[test]
fn set_role_in_a_failing_migration_does_not_leak_into_the_caller() {
    let Some(db) = db() else { return };
    let role = format!("{}_r", db.name);
    db.write(
        "0001_role",
        &format!("CREATE ROLE {role};\nSET ROLE {role};\nCREATE TABLE x ();"),
    );
    let mut c = db.client();
    let e = migrate(&mut c, &db.dir, &Options::default()).unwrap_err();
    assert!(matches!(e, MigrateError::Db { .. }), "{e:?}");
    assert_eq!(show(&mut c, "role"), "none");
    let user: String = c.query_one("SELECT current_user", &[]).unwrap().get(0);
    assert_eq!(user, "postgres");
    let role_exists: bool = c
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)",
            &[&role],
        )
        .unwrap()
        .get(0);
    assert!(
        !role_exists,
        "the failed migration's role was not rolled back"
    );
    assert!(db.applied().is_empty());
}

#[test]
fn migration_dropping_the_migrations_table_fails_and_keeps_the_table() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    db.write("0002_evil", "DROP TABLE diesel_kit.migrations;");
    let e = run(&db).unwrap_err();
    assert!(matches!(e, MigrateError::Db { .. }), "{e:?}");
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(!db.lock_held());
}

#[test]
fn duration_is_measured_and_recorded() {
    let Some(db) = db() else { return };
    db.write("0001_sleep", "SELECT pg_sleep(0.3);");
    let r = migrate(&mut db.client(), &db.dir, &Options::default()).unwrap();
    assert!(r.applied[0].duration >= Duration::from_millis(300));
    assert!(db.rows()[0].2 >= 300);
    let recent: bool = db
        .client()
        .query_one(
            "SELECT applied_at > now() - interval '1 minute' FROM diesel_kit.migrations",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(recent);
}

// ---- no-transaction ----------------------------------------------------------------------------------------------

/// `CREATE INDEX CONCURRENTLY` only succeeds outside a transaction.
const CIC: &str = "CREATE TABLE t (n int);\nCREATE INDEX CONCURRENTLY i ON t (n);\n";

#[test]
fn directive_placement_agrees_with_the_linter() {
    // (directive prefix, does the contract make it the first non-blank line?)
    let cases: [(&str, bool); 12] = [
        ("-- diesel-kit: no-transaction\n", true),
        ("\u{feff}-- diesel-kit: no-transaction\n", true),
        ("\n\n  \t\n-- diesel-kit: no-transaction\n", true),
        ("-- diesel-kit: no-transaction\r\n", true),
        ("\r\n\r\n-- diesel-kit: no-transaction\r\n", true),
        ("   -- diesel-kit: no-transaction   \n", true),
        ("-- DIESEL-KIT : NO-TRANSACTION\n", true),
        ("-- diesel-kit: no-transaction\r", true),
        ("-- a comment\n-- diesel-kit: no-transaction\n", false),
        ("/* c */\n-- diesel-kit: no-transaction\n", false),
        ("SELECT 1;\n-- diesel-kit: no-transaction\n", false),
        ("-- diesel-kit: no-transaction because CIC\n", false),
    ];
    let Some(db) = db() else {
        // the linter half runs offline
        for (prefix, first) in cases {
            assert_eq!(
                lint_sql(&format!("{prefix}{CIC}")).is_ok(),
                first,
                "{prefix:?}"
            );
        }
        return;
    };
    let mut wrong = Vec::new();
    for (i, (prefix, first)) in cases.into_iter().enumerate() {
        let sql = format!("{prefix}{CIC}")
            .replace("TABLE t", &format!("TABLE t{i}"))
            .replace(" i ON t ", &format!(" i{i} ON t{i} "));
        if lint_sql(&sql).is_ok() != first {
            wrong.push(format!("lint {prefix:?}"));
        }
        let dir = db.dir.join(format!("case{i}"));
        std::fs::create_dir_all(dir.join("0001_x")).unwrap();
        std::fs::write(dir.join("0001_x/migration.sql"), &sql).unwrap();
        db.client()
            .batch_execute("DROP SCHEMA IF EXISTS diesel_kit CASCADE")
            .unwrap();
        let r = run_with(&db, &dir, &Options::default());
        // first non-blank line: runs outside a transaction; anywhere else only a comment, so CIC fails with 25001
        let ok = if first {
            r.is_ok()
        } else {
            r.as_ref().err().and_then(sqlstate) == Some("25001")
        };
        if !ok {
            wrong.push(format!("migrate {prefix:?}: {r:?}"));
        }
    }
    // contract: the BOM-prefixed and lone-\r variants are accepted by the linter but fail in migrate
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn no_transaction_failure_midway_is_partially_applied_and_an_idempotent_rerun_finishes() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a (n int);");
    db.write(
        "0002_idx",
        "-- diesel-kit: no-transaction\nCREATE TABLE IF NOT EXISTS b (n int);\nCREATE INDEX CONCURRENTLY IF NOT EXISTS bi ON b (n);\nSELECT 1/0;\nCREATE TABLE IF NOT EXISTS z ();",
    );
    db.write("0003_c", "CREATE TABLE c ();");
    let mut c = db.client();
    c.batch_execute("SET lock_timeout = '777ms'").unwrap();
    match migrate(&mut c, &db.dir, &Options::default()).unwrap_err() {
        MigrateError::PartiallyApplied { name, sqlstate, .. } => {
            assert_eq!(name, "0002_idx");
            assert_eq!(sqlstate.as_deref(), Some("22012"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(show(&mut c, "lock_timeout"), "777ms");
    assert!(!db.lock_held());
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(db.exists("b") && db.exists("bi") && !db.exists("z") && !db.exists("c"));
    db.write(
        "0002_idx",
        "-- diesel-kit: no-transaction\nCREATE TABLE IF NOT EXISTS b (n int);\nCREATE INDEX CONCURRENTLY IF NOT EXISTS bi ON b (n);\nCREATE TABLE IF NOT EXISTS z ();",
    );
    assert_eq!(
        migrate(&mut c, &db.dir, &Options::default())
            .unwrap()
            .applied
            .len(),
        2
    );
    assert_eq!(db.applied(), ["0001_a", "0002_idx", "0003_c"]);
    assert_eq!(show(&mut c, "lock_timeout"), "777ms");
}

#[test]
fn no_transaction_split_respects_strings_dollar_quotes_and_comments() {
    let Some(db) = db() else { return };
    db.write(
        "0001_x",
        "-- diesel-kit: no-transaction\n\
         CREATE TABLE t (v text);\n\
         INSERT INTO t VALUES ('a;b'), ('c'';d'), ($q$e;f$q$);\n\
         CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $$ BEGIN PERFORM 1; RETURN 1; END; $$;\n\
         -- a ; in a comment\n\
         /* another ; /* nested ; */ */\n\
         CREATE INDEX CONCURRENTLY ti ON t (v);\n\
         CREATE TABLE \"we;ird\" ()",
    );
    run(&db).unwrap();
    let mut c = db.client();
    let vals: Vec<String> = c
        .query("SELECT v FROM t ORDER BY v", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(vals, ["a;b", "c';d", "e;f"]);
    let f: i32 = c.query_one("SELECT f()", &[]).unwrap().get(0);
    assert_eq!(f, 1);
    assert!(db.exists("ti") && db.exists("\"we;ird\""));
}

#[test]
fn no_transaction_split_respects_backslash_escapes_in_e_strings() {
    let Some(db) = db() else { return };
    db.write(
        "0001_x",
        "-- diesel-kit: no-transaction\nCREATE TABLE t (v text);\nINSERT INTO t VALUES (E'c\\';d');\n",
    );
    // migrate.md: statements are split so that `;` in strings is safe; E'c\';d' is cut at its `;` (42601)
    let r = run(&db);
    assert!(r.is_ok(), "{r:?}");
    let v: String = db
        .client()
        .query_one("SELECT v FROM t", &[])
        .unwrap()
        .get(0);
    assert_eq!(v, "c';d");
}

#[test]
fn no_transaction_migration_changing_session_settings_does_not_leak_lock_timeout() {
    let Some(db) = db() else { return };
    db.write(
        "0001_x",
        "-- diesel-kit: no-transaction\nSET lock_timeout = '9min';\nCREATE TABLE t ();",
    );
    let mut c = db.client();
    c.batch_execute("SET lock_timeout = '42ms'").unwrap();
    migrate(&mut c, &db.dir, &Options::default()).unwrap();
    assert_eq!(show(&mut c, "lock_timeout"), "42ms");
}

// ---- lock_timeout ------------------------------------------------------------------------------------------------

#[test]
fn default_lock_timeout_is_five_seconds() {
    assert_eq!(Options::default().lock_timeout, Duration::from_secs(5));
}

#[test]
fn zero_lock_timeout_waits_for_the_lock_instead_of_failing() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    db.write("0002_alter", "ALTER TABLE a ADD COLUMN m int;");
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let start = Instant::now();
    let r = std::thread::scope(|s| {
        let h = s.spawn(|| {
            run_with(
                &db,
                &db.dir,
                &Options {
                    lock_timeout: Duration::ZERO,
                },
            )
        });
        std::thread::sleep(Duration::from_secs(1));
        holder.batch_execute("ROLLBACK").unwrap();
        h.join().unwrap()
    });
    assert_eq!(r.unwrap(), ["0002_alter"]);
    assert!(start.elapsed() >= Duration::from_secs(1));
}

#[test]
fn sub_millisecond_lock_timeout_does_not_silently_disable_it() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    run(&db).unwrap();
    db.write("0002_alter", "ALTER TABLE a ADD COLUMN m int;");
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let start = Instant::now();
    let (r, took) = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let r = run_with(
                &db,
                &db.dir,
                &Options {
                    lock_timeout: Duration::from_micros(500),
                },
            );
            (r, start.elapsed())
        });
        std::thread::sleep(Duration::from_secs(3));
        holder.batch_execute("ROLLBACK").unwrap();
        h.join().unwrap()
    });
    // contract: only Duration::ZERO disables lock_timeout; 500µs is rounded to 0 ms and the migration waited for the lock
    assert!(
        took < Duration::from_millis(2500) && r.is_err(),
        "waited {took:?}: {r:?}"
    );
}

#[test]
fn huge_lock_timeout_does_not_panic_and_leaves_a_consistent_state() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write(
        "0002_b",
        "-- diesel-kit: no-transaction\nCREATE TABLE b ();",
    );
    let mut c = db.client();
    let before = show(&mut c, "lock_timeout");
    let r = migrate(
        &mut c,
        &db.dir,
        &Options {
            lock_timeout: Duration::MAX,
        },
    );
    if let Ok(rep) = r {
        assert_eq!(rep.applied.len(), 2);
    } else {
        assert!(db.applied().is_empty());
        assert!(!db.exists("a") && !db.exists("b"));
    }
    assert_eq!(show(&mut c, "lock_timeout"), before);
    assert!(!db.lock_held());
}

// ---- status ------------------------------------------------------------------------------------------------------

#[test]
fn status_is_read_only_lock_free_and_works_while_a_runner_holds_the_lock() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write("0002_b", "CREATE TABLE b ();");
    let mut holder = db.client();
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .unwrap();
    let mut c = db.client();
    c.batch_execute("SET default_transaction_read_only = on; SET lock_timeout = '50ms'")
        .unwrap();
    let start = Instant::now();
    let s = status(&mut c, &db.dir).unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(s.applied.is_empty());
    assert_eq!(s.pending, ["0001_a", "0002_b"]);
    assert!(!db.schema_exists());
    let mine: i64 = c
        .query_one(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(mine, 0);
    holder
        .execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
        .unwrap();
    run_with(&db, &db.dir, &Options::default()).unwrap();
    db.write("0003_c", "CREATE TABLE c ();");
    let rows = db.rows();
    let s = status(&mut c, &db.dir).unwrap();
    assert_eq!(s.applied, ["0001_a", "0002_b"]);
    assert_eq!(s.pending, ["0003_c"]);
    assert_eq!(db.rows(), rows);
}

// ---- hostile -----------------------------------------------------------------------------------------------------

#[test]
fn hostile_folder_names_are_stored_verbatim_and_never_executed() {
    let Some(db) = db() else { return };
    db.write("0000_t", "CREATE TABLE t ();");
    let long = format!("0003_{}", "ñ".repeat(120));
    let names = [
        "0001_x');DROP TABLE t;--",
        "0002_ñ😀\"q'uote$$ \\n",
        long.as_str(),
        "0004_\u{202e}rtl\u{0301}",
    ];
    for n in names {
        db.write(n, "SELECT 1;");
    }
    let applied = run(&db).unwrap();
    assert_eq!(applied.len(), 5);
    assert!(db.exists("t"));
    let stored = db.applied();
    for n in names {
        assert!(stored.iter().any(|s| s == n), "{n:?} not stored verbatim");
    }
    assert!(run(&db).unwrap().is_empty());
}

#[test]
fn large_migrations_apply_in_both_modes() {
    let Some(db) = db() else { return };
    let mut big = String::from("CREATE TABLE big (n int, s text);\n");
    big.extend((0..20_000).map(|i| format!("INSERT INTO big VALUES ({i}, 'x;y{i}');\n")));
    db.write("0001_big", &big);
    let mut no_tx = String::from("-- diesel-kit: no-transaction\nCREATE TABLE big2 (n int);\n");
    no_tx.extend((0..3_000).map(|i| format!("INSERT INTO big2 VALUES ({i});\n")));
    db.write("0002_big", &no_tx);
    assert_eq!(run(&db).unwrap().len(), 2);
    let mut c = db.client();
    let n: i64 = c.query_one("SELECT count(*) FROM big", &[]).unwrap().get(0);
    let m: i64 = c
        .query_one("SELECT count(*) FROM big2", &[])
        .unwrap()
        .get(0);
    assert_eq!((n, m), (20_000, 3_000));
}

#[test]
fn missing_directory_is_io_and_touches_nothing() {
    let Some(db) = db() else { return };
    let gone = db.dir.join("does-not-exist");
    assert!(matches!(
        run_with(&db, &gone, &Options::default()),
        Err(MigrateError::Io(_))
    ));
    assert!(matches!(
        status(&mut db.client(), &gone),
        Err(MigrateError::Io(_))
    ));
    assert!(!db.schema_exists());
}

#[test]
fn unreadable_migration_is_io_and_no_migration_runs() {
    use std::os::unix::fs::PermissionsExt;
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write("0002_b", "CREATE TABLE b ();");
    let f = db.dir.join("0002_b/migration.sql");
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&f).is_ok() {
        eprintln!("skipped: running as a user that ignores file permissions");
        return;
    }
    let r = run(&db);
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(r, Err(MigrateError::Io(_))), "{r:?}");
    assert!(!db.exists("a"));
    assert!(db.applied().is_empty());
}

#[test]
fn non_utf8_migration_is_an_error_not_a_panic_and_nothing_runs() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write_bytes("0002_b", b"CREATE TABLE b (); -- \xff\xfe\n");
    let r = run(&db);
    assert!(r.is_err(), "{r:?}");
    assert!(!db.exists("a"));
}

#[test]
fn killed_connection_is_an_error_without_connection_data_and_frees_the_lock() {
    let Some(db) = db() else { return };
    db.write("0001_a", "CREATE TABLE a ();");
    db.write(
        "0002_kill",
        "SELECT pg_terminate_backend(pg_backend_pid());",
    );
    let mut c = Client::connect(&format!("{} password=s3cr3t-pw", db.url), NoTls).unwrap();
    let e = migrate(&mut c, &db.dir, &Options::default()).unwrap_err();
    let text = format!("{e} {e:?}");
    for leak in ["s3cr3t-pw", "127.0.0.1", "host=", "user=", &db.name] {
        assert!(!text.contains(leak), "{leak:?} in {text}");
    }
    assert_eq!(db.applied(), ["0001_a"]);
    assert!(!db.lock_held());
}
