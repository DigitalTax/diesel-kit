//! Issue #8 (`check`) attacked from the contract (`docs/check.md`, `docs/migrate.md`, `docs/lint.md`,
//! `docs/generate.md`): scratch-database safety, a read-only target, every failure id with its closest true negative,
//! all failures in one run, replay semantics (`no-transaction`, session `SET`s, transaction control), drift precision,
//! hostile files and identifiers, connection errors, concurrency and determinism.
//!
//! Runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`.
//! Tests compare the set of `dk_check_*` databases of the whole server, so they run one at a time.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use diesel_kit::check::{CheckError, CheckReport, Failure, ObjectDrift, Options, check};
use diesel_kit::model::{Column, ObjectName, PrimaryKey, SqlType, Table};
use diesel_kit::{Model, catalog, generate, migrate, schema};
use postgres::{Client, Config, NoTls};

// ---- harness (same connection scheme as tests/check.rs) -----------------------------------------------------------

static N: AtomicUsize = AtomicUsize::new(0);
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Env {
    _serial: std::sync::MutexGuard<'static, ()>,
    config: Config,
    dir: PathBuf,
    /// Databases this test created on purpose (targets, decoys): dropped at the end.
    owned: std::cell::RefCell<Vec<String>>,
    /// `dk_check_*` databases that existed before the test.
    before: BTreeSet<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Ok(mut admin) = self.config.connect(NoTls) {
            for name in self.owned.borrow().iter() {
                let _ = admin
                    .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"));
            }
        }
    }
}

fn new_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dk-check-adv-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn env() -> Option<Env> {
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
        .unwrap()
        .trim()
        .to_owned();
    let mut config = Config::new();
    config
        .host("127.0.0.1")
        .port(port.parse().unwrap())
        .user("postgres")
        .dbname("postgres");
    let serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut env = Env {
        _serial: serial,
        config,
        dir: new_dir(),
        owned: std::cell::RefCell::new(Vec::new()),
        before: BTreeSet::new(),
    };
    env.before = env.check_dbs();
    Some(env)
}

impl Env {
    fn admin(&self) -> Client {
        self.config.connect(NoTls).unwrap()
    }

    fn check_dbs(&self) -> BTreeSet<String> {
        self.admin()
            .query(
                "SELECT datname FROM pg_database WHERE datname LIKE 'dk\\_check\\_%'",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// Every `dk_check_*` database now is one that existed before or one the test made on purpose.
    fn assert_no_scratch_left(&self) {
        let now = self.check_dbs();
        let owned: BTreeSet<String> = self.owned.borrow().iter().cloned().collect();
        let left: Vec<_> = now
            .difference(&self.before)
            .filter(|n| !owned.contains(*n))
            .collect();
        assert!(left.is_empty(), "scratch databases left behind: {left:?}");
    }

    /// A database the test owns (dropped at the end).
    fn create_db(&self, name: &str) -> Client {
        let mut admin = self.admin();
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE \"{name}\""))
            .unwrap();
        self.owned.borrow_mut().push(name.to_owned());
        let mut cfg = self.config.clone();
        cfg.dbname(name);
        cfg.connect(NoTls).unwrap()
    }

    fn target(&self) -> Client {
        let name = format!(
            "dk_cadv_target_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        self.create_db(&name)
    }

    fn generate(&self, name: &str, model: &Model) {
        generate::generate(&self.dir, name, model, None)
            .unwrap()
            .unwrap();
    }

    fn write(&self, name: &str, sql: &str) {
        write_in(&self.dir, name, sql);
    }

    /// A hand-written migration whose snapshot says `model` (so `schema-not-generated` stays quiet).
    fn write_with_snapshot(&self, name: &str, sql: &str, model: &Model) {
        let m = generate::plan(
            generate::latest_snapshot(&self.dir)
                .unwrap()
                .as_ref()
                .map(|l| &l.snapshot),
            model,
            None,
        )
        .unwrap()
        .unwrap();
        self.write(name, sql);
        m.snapshot
            .write(self.dir.join(name).join("snapshot.json"))
            .unwrap();
    }

    fn try_check(
        &self,
        model: &Model,
        target: Option<&mut Client>,
    ) -> Result<CheckReport, CheckError> {
        check(&self.config, &self.dir, model, target, &Options::default())
    }

    fn check(&self, model: &Model, target: Option<&mut Client>) -> CheckReport {
        let r = self.try_check(model, target).unwrap();
        self.assert_no_scratch_left();
        r
    }
}

fn write_in(dir: &Path, name: &str, sql: &str) {
    let d = dir.join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("migration.sql"), sql).unwrap();
}

fn ids(r: &CheckReport) -> Vec<&'static str> {
    r.failures.iter().map(Failure::id).collect()
}

fn drift(r: &CheckReport) -> Option<&Vec<ObjectDrift>> {
    r.failures.iter().find_map(|f| match f {
        Failure::ReplayDrift { objects } => Some(objects),
        _ => None,
    })
}

fn drift_objects(r: &CheckReport) -> Vec<String> {
    drift(r)
        .map(|o| o.iter().map(|o| o.object.clone()).collect())
        .unwrap_or_default()
}

fn v1() -> Model {
    schema! {
        table users {
            id: bigint().primary_key(),
            email: text().not_null(),
        }
    }
}

fn v2() -> Model {
    schema! {
        table users {
            id: bigint().primary_key(),
            email: text().not_null(),
            name: text(),
        }
    }
}

fn rows(c: &mut Client, sql: &str) -> Vec<String> {
    c.query(sql, &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

fn applied_rows(c: &mut Client) -> Vec<String> {
    rows(
        c,
        "SELECT name || ' ' || sha256 || ' ' || applied_at::text || ' ' || duration_ms FROM diesel_kit.migrations ORDER BY name",
    )
}

// ---- scratch-database safety ---------------------------------------------------------------------------------------

#[test]
fn databases_named_like_scratch_ones_survive_every_outcome() {
    let Some(env) = env() else { return };
    let decoys = [
        format!("dk_check_{:x}_0_0", std::process::id()),
        format!("dk_check_{}_0_0", std::process::id()),
        "dk_check_decoy".to_owned(),
        "dk_check_1_2_3".to_owned(),
    ];
    for d in &decoys {
        env.create_db(d)
            .batch_execute("CREATE TABLE keep (v text); INSERT INTO keep VALUES ('alive')")
            .unwrap();
    }
    env.generate("init", &v1());
    // pass, a failure, and an error after the scratch databases exist
    assert!(env.check(&v1(), None).is_ok());
    env.write("0002_broken", "ALTER TABLE nope ADD COLUMN x int;");
    assert_eq!(ids(&env.check(&v1(), None)), ["replay-failed"]);
    std::fs::remove_dir_all(env.dir.join("0002_broken")).unwrap();
    let bad: Model = schema! {
        table users { id: bigint().primary_key(), email: text().not_null(), }
        raw broken { kind = function, create = "CREATE FUNCTION broken( RETURNS", drop = "DROP FUNCTION broken()" }
    };
    assert!(env.try_check(&bad, None).is_err());
    env.assert_no_scratch_left();
    for d in &decoys {
        let mut cfg = env.config.clone();
        cfg.dbname(d);
        let mut c = cfg
            .connect(NoTls)
            .unwrap_or_else(|e| panic!("decoy {d} was dropped: {e}"));
        assert_eq!(rows(&mut c, "SELECT v FROM keep"), ["alive"], "{d}");
    }
}

#[test]
fn no_scratch_database_left_after_any_failure_or_error() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    // schema-not-generated + replay-drift
    env.check(&v2(), None);
    // dangerous + replay-drift
    env.write(
        "0002_hand",
        "CREATE INDEX users_email_idx ON users (email);",
    );
    assert!(!env.check(&v1(), None).is_ok());
    // lint-invalid
    env.write(
        "0003_bad_comment",
        "-- diesel-kit: allow nonsense -- why\nSELECT 1;",
    );
    assert!(ids(&env.check(&v1(), None)).contains(&"lint-invalid"));
    std::fs::remove_dir_all(env.dir.join("0003_bad_comment")).unwrap();
    // replay-failed, transaction control, partially applied no-transaction
    for (name, sql) in [
        ("0003_broken", "ALTER TABLE nope ADD COLUMN x int;"),
        ("0003_tc", "CREATE TABLE a (id int);\nCOMMIT;"),
        (
            "0003_partial",
            "-- diesel-kit: no-transaction\nCREATE TABLE b (id int);\nSELECT 1/0;",
        ),
    ] {
        env.write(name, sql);
        let r = env.check(&v1(), None);
        assert!(
            ids(&r).contains(&"replay-failed"),
            "{name}: {:?}",
            r.failures
        );
        std::fs::remove_dir_all(env.dir.join(name)).unwrap();
    }
    // CheckError::Db after both scratch databases exist (the schema itself does not apply)
    let bad: Model = schema! {
        table users { id: bigint().primary_key(), email: text().not_null(), }
        raw broken { kind = function, create = "CREATE FUNCTION broken( RETURNS", drop = "DROP FUNCTION broken()" }
    };
    assert!(matches!(env.try_check(&bad, None), Err(CheckError::Db(_))));
    env.assert_no_scratch_left();
    // CheckError::Io: folder without migration.sql
    std::fs::create_dir_all(env.dir.join("0009_empty")).unwrap();
    assert!(matches!(env.try_check(&v1(), None), Err(CheckError::Io(_))));
    env.assert_no_scratch_left();
    std::fs::remove_dir_all(env.dir.join("0009_empty")).unwrap();
    // CheckError::Generate: unreadable snapshot
    std::fs::write(env.dir.join("0001_init/snapshot.json"), "{ not json").unwrap();
    assert!(matches!(
        env.try_check(&v1(), None),
        Err(CheckError::Generate(_))
    ));
    env.assert_no_scratch_left();
}

#[test]
fn concurrent_checks_on_one_server_each_clean_only_their_own() {
    let Some(env) = env() else { return };
    let dirs: Vec<PathBuf> = (0..4).map(|_| new_dir()).collect();
    for (i, d) in dirs.iter().enumerate() {
        generate::generate(d, "init", &v1(), None).unwrap().unwrap();
        if i % 2 == 1 {
            write_in(d, "0002_broken", "ALTER TABLE nope ADD COLUMN x int;");
        }
    }
    let results: Vec<Vec<&'static str>> = std::thread::scope(|s| {
        let hs: Vec<_> = dirs
            .iter()
            .map(|d| {
                let cfg = env.config.clone();
                s.spawn(move || {
                    (0..3)
                        .map(|_| ids(&check(&cfg, d, &v1(), None, &Options::default()).unwrap()))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    for (i, r) in results.iter().enumerate() {
        let expected: &[&str] = if (i / 3) % 2 == 1 {
            &["replay-failed"]
        } else {
            &[]
        };
        assert_eq!(r, expected, "run {i}");
    }
    env.assert_no_scratch_left();
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

// ---- connection errors -----------------------------------------------------------------------------------------------

#[test]
fn scratch_server_errors_are_check_errors_without_secrets() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let secret = "hunter2-Sup3r-secret";

    // a role that may not CREATE DATABASE
    env.admin()
        .batch_execute(&format!(
            "DROP ROLE IF EXISTS dk_cadv_nocreate; CREATE ROLE dk_cadv_nocreate LOGIN NOCREATEDB PASSWORD '{secret}'"
        ))
        .unwrap();
    let mut cfg = env.config.clone();
    cfg.user("dk_cadv_nocreate").password(secret);
    let e = check(&cfg, &env.dir, &v1(), None, &Options::default()).unwrap_err();
    let text = e.to_string();
    assert!(matches!(e, CheckError::Db(_)), "{e:?}");
    assert!(text.contains("permission denied"), "{text}");
    assert!(
        !text.contains(secret) && !format!("{e:?}").contains(secret),
        "{text}"
    );
    env.assert_no_scratch_left();

    // the admin database of the scratch config does not exist
    let mut cfg = env.config.clone();
    cfg.dbname("dk_cadv_no_such_db").password(secret);
    let e = check(&cfg, &env.dir, &v1(), None, &Options::default()).unwrap_err();
    assert!(matches!(e, CheckError::Db(_)), "{e:?}");
    assert!(!format!("{e} {e:?}").contains(secret));

    // unreachable server
    let mut cfg = env.config.clone();
    cfg.port(1)
        .password(secret)
        .connect_timeout(Duration::from_secs(5));
    let e = check(&cfg, &env.dir, &v1(), None, &Options::default()).unwrap_err();
    assert!(matches!(e, CheckError::Db(_)), "{e:?}");
    assert!(!format!("{e} {e:?}").contains(secret));
    env.assert_no_scratch_left();
    env.admin()
        .batch_execute("DROP ROLE dk_cadv_nocreate")
        .unwrap();
}

// ---- target is only read -------------------------------------------------------------------------------------------

#[test]
fn target_is_never_written_even_on_a_read_only_session() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.generate("add_name", &v2());
    let mut target = env.target();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();
    target
        .batch_execute("SET default_transaction_read_only = on")
        .unwrap();
    let cat = catalog::dump(&mut target).unwrap();
    let applied = applied_rows(&mut target);

    assert!(env.check(&v2(), Some(&mut target)).is_ok());
    let f = env.dir.join("0002_add_name/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{sql}\n-- edited")).unwrap();
    assert_eq!(
        ids(&env.check(&v2(), Some(&mut target))),
        ["applied-edited"]
    );
    std::fs::write(&f, &sql).unwrap();

    assert_eq!(catalog::dump(&mut target).unwrap(), cat);
    assert_eq!(applied_rows(&mut target), applied);
    // the session is still usable and unchanged
    assert_eq!(
        rows(&mut target, "SHOW default_transaction_read_only"),
        ["on"]
    );
}

#[test]
fn target_without_migrations_table_is_not_initialised() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let mut target = env.target();
    target
        .batch_execute("SET default_transaction_read_only = on")
        .unwrap();
    let r = env.check(&v1(), Some(&mut target));
    assert!(r.is_ok(), "{:?}", r.failures);
    let n: i64 = target
        .query_one(
            "SELECT count(*) FROM pg_namespace WHERE nspname = 'diesel_kit'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
}

#[test]
fn pending_migrations_on_the_target_are_not_a_failure() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let mut target = env.target();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();
    env.generate("add_name", &v2());
    assert!(env.check(&v2(), Some(&mut target)).is_ok());
}

#[test]
fn applied_edited_reports_the_first_of_several() {
    // docs/check.md: "applied-* stop at the first migration found (as migrate does)"
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.generate("add_name", &v2());
    let mut target = env.target();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();
    for m in ["0001_init", "0002_add_name"] {
        let f = env.dir.join(m).join("migration.sql");
        let sql = std::fs::read_to_string(&f).unwrap();
        std::fs::write(&f, format!("{sql}\n-- edited")).unwrap();
    }
    let r = env.check(&v2(), Some(&mut target));
    assert_eq!(
        r.failures,
        [Failure::AppliedEdited {
            name: "0001_init".into()
        }]
    );
    assert!(r.failures[0].to_string().contains("0001_init"));
    assert!(r.failures[0].to_string().contains("new migration"));
}

#[test]
fn applied_missing_names_the_folder_and_whitespace_edit_counts() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.generate("add_name", &v2());
    let mut target = env.target();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();
    // one trailing newline is an edit (sha256 of the raw bytes)
    let f = env.dir.join("0002_add_name/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{sql}\n")).unwrap();
    assert_eq!(
        env.check(&v2(), Some(&mut target)).failures,
        [Failure::AppliedEdited {
            name: "0002_add_name".into()
        }]
    );
    std::fs::remove_dir_all(env.dir.join("0002_add_name")).unwrap();
    let r = env.check(&v1(), Some(&mut target));
    assert_eq!(
        r.failures,
        [Failure::AppliedMissing {
            name: "0002_add_name".into()
        }]
    );
    assert!(r.failures[0].to_string().contains("version control"));
}

// ---- every failure in one run ----------------------------------------------------------------------------------------

#[test]
fn several_failures_are_all_reported_in_one_run() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_hand",
        "ALTER TABLE users ADD COLUMN extra int;\nCREATE INDEX users_email_idx ON users (email);",
    );
    let mut target = env.target();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();
    let f = env.dir.join("0001_init/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{sql}\n-- edited")).unwrap();
    let r = env.check(&v2(), Some(&mut target));
    let got: BTreeSet<_> = ids(&r).into_iter().collect();
    let want: BTreeSet<_> = [
        "schema-not-generated",
        "dangerous-migration",
        "applied-edited",
        "replay-drift",
    ]
    .into_iter()
    .collect();
    assert_eq!(got, want, "{:?}", r.failures);
    assert_eq!(r.failures.len(), 4);
}

#[test]
fn lint_invalid_in_one_migration_does_not_hide_dangerous_statements_in_another() {
    // contract: check "runs every check and reports every failure"; lint-invalid means *that* migration cannot be linted
    let Some(env) = env() else { return };
    env.generate("init", &v2());
    env.generate("drop_name", &v1());
    env.write(
        "0003_bad_comment",
        "-- diesel-kit: allow nonsense -- why\nSELECT 1;",
    );
    let r = env.check(&v1(), None);
    assert!(ids(&r).contains(&"lint-invalid"), "{:?}", r.failures);
    assert!(
        ids(&r).contains(&"dangerous-migration"),
        "0002 DROP COLUMN not reported: {:?}",
        r.failures
    );
}

#[test]
fn lint_invalid_names_the_file() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_bad_comment",
        "-- diesel-kit: allow nonsense -- why\nSELECT 1;",
    );
    let r = env.check(&v1(), None);
    let f = r
        .failures
        .iter()
        .find(|f| f.id() == "lint-invalid")
        .unwrap();
    assert!(f.to_string().contains("0002_bad_comment"), "{f}");
}

#[test]
fn replay_failed_still_reports_the_other_checks() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write("0002_broken", "ALTER TABLE nope ADD COLUMN x int;");
    let r = env.check(&v2(), None);
    assert_eq!(ids(&r), ["schema-not-generated", "replay-failed"]);
    assert!(
        r.notes.iter().any(|n| n.contains("replay-drift")),
        "{:?}",
        r.notes
    );
    let Failure::ReplayFailed { migration, .. } = &r.failures[1] else {
        panic!()
    };
    assert_eq!(migration.as_deref(), Some("0002_broken"));
}

#[test]
fn replay_failed_on_transaction_control_and_partial_no_transaction_names_the_migration() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write("0002_tc", "CREATE TABLE a (id int);\nCOMMIT;");
    let r = env.check(&v1(), None);
    let Some(Failure::ReplayFailed { migration, .. }) =
        r.failures.iter().find(|f| f.id() == "replay-failed")
    else {
        panic!("{:?}", r.failures)
    };
    assert_eq!(migration.as_deref(), Some("0002_tc"));
    std::fs::remove_dir_all(env.dir.join("0002_tc")).unwrap();

    env.write(
        "0002_partial",
        "-- diesel-kit: no-transaction\nCREATE TABLE b (id int);\nSELECT 1/0;",
    );
    let r = env.check(&v1(), None);
    let Some(Failure::ReplayFailed { migration, message }) =
        r.failures.iter().find(|f| f.id() == "replay-failed")
    else {
        panic!("{:?}", r.failures)
    };
    assert_eq!(migration.as_deref(), Some("0002_partial"));
    assert!(message.contains("division by zero"), "{message}");
}

// ---- closest true negatives ------------------------------------------------------------------------------------------

#[test]
fn acknowledgement_with_an_empty_reason_still_fails() {
    let Some(env) = env() else { return };
    env.generate("init", &v2());
    env.generate("drop_name", &v1());
    let f = env.dir.join("0002_drop_name/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(
        &f,
        format!("-- diesel-kit: allow ban-drop-column --\n{sql}"),
    )
    .unwrap();
    assert_eq!(ids(&env.check(&v1(), None)), ["dangerous-migration"]);
    std::fs::write(
        &f,
        format!("-- diesel-kit: allow ban-drop-column -- archived\n{sql}"),
    )
    .unwrap();
    assert!(env.check(&v1(), None).is_ok());
}

#[test]
fn empty_schema_and_no_migrations_pass() {
    let Some(env) = env() else { return };
    let r = env.check(&Model::new(), None);
    assert!(r.is_ok(), "{:?}", r.failures);
    assert!(r.notes.is_empty(), "{:?}", r.notes);
}

#[test]
fn empty_migrations_with_a_schema_fail_twice() {
    let Some(env) = env() else { return };
    let r = env.check(&v1(), None);
    assert_eq!(ids(&r), ["schema-not-generated", "replay-drift"]);
    assert!(
        r.failures[0].to_string().contains("CREATE TABLE"),
        "{}",
        r.failures[0]
    );
}

#[test]
fn ambiguous_renames_do_not_abort() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let renamed: Model = schema! {
        table accounts { id: bigint().primary_key(), email: text().not_null(), }
    };
    let r = env
        .try_check(&renamed, None)
        .expect("ambiguous renames must not be a CheckError");
    env.assert_no_scratch_left();
    let Some(Failure::SchemaNotGenerated { changes }) = r.failures.first() else {
        panic!("{:?}", r.failures)
    };
    assert!(
        changes.iter().any(|c| c.contains("CREATE TABLE")),
        "{changes:?}"
    );
    assert!(
        changes.iter().any(|c| c.contains("DROP TABLE")),
        "{changes:?}"
    );
}

#[test]
fn missing_migrations_folder_is_an_error() {
    // docs/check.md: CheckError for an "unreadable folder"; a typo'd path must not pass a CI gate
    let Some(env) = env() else { return };
    let r = check(
        &env.config,
        env.dir.join("does-not-exist"),
        &Model::new(),
        None,
        &Options::default(),
    );
    assert!(matches!(r, Err(CheckError::Io(_))), "{r:?}");
    env.assert_no_scratch_left();
}

#[test]
fn non_utf8_migration_is_an_io_error_and_cleans_up() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let d = env.dir.join("0002_latin1");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("migration.sql"), b"-- caf\xe9\nSELECT 1;\n").unwrap();
    let r = env.try_check(&v1(), None);
    let Err(CheckError::Io(m)) = &r else {
        panic!("{r:?}")
    };
    assert!(m.contains("0002_latin1"), "{m}");
    env.assert_no_scratch_left();
}

// ---- replay semantics match migrate ----------------------------------------------------------------------------------

#[test]
fn no_transaction_concurrent_index_replays_and_matches() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let with_index: Model = schema! {
        table users {
            id: bigint().primary_key(),
            email: text().not_null(),
            index("users_email_idx", [email]),
        }
    };
    env.write_with_snapshot(
        "0002_idx",
        "-- diesel-kit: no-transaction\nCREATE INDEX CONCURRENTLY IF NOT EXISTS \"users_email_idx\" ON \"public\".\"users\" (\"email\");\n",
        &with_index,
    );
    let r = env.check(&with_index, None);
    assert!(r.is_ok(), "{:?}", r.failures);
}

#[test]
fn session_set_in_a_migration_does_not_leak_into_the_next_on_replay() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write("0002_app", "CREATE SCHEMA app;\nSET search_path TO app;");
    env.write("0003_t", "CREATE TABLE t (id int);");
    let objects = drift_objects(&env.check(&v1(), None));
    assert!(
        objects.contains(&"table public.t".to_owned()),
        "{objects:?}"
    );
    assert!(
        !objects.iter().any(|o| o.starts_with("table app.")),
        "{objects:?}"
    );
}

#[test]
fn lock_timeout_option_is_accepted_for_replay() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    for t in [
        Duration::ZERO,
        Duration::from_nanos(1),
        Duration::from_secs(u64::MAX / 4),
    ] {
        let mut o = Options::default();
        o.migrate.lock_timeout = t;
        let r = check(&env.config, &env.dir, &v1(), None, &o).unwrap();
        assert!(r.is_ok(), "{t:?}: {:?}", r.failures);
    }
    env.assert_no_scratch_left();
}

// ---- replay-drift precision -------------------------------------------------------------------------------------------

#[test]
fn drift_names_each_hand_written_object_and_its_direction() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_hand",
        "ALTER TABLE users ALTER COLUMN email SET DEFAULT 'x';\n\
         CREATE SEQUENCE public.s;\n\
         CREATE FUNCTION public.g() RETURNS int LANGUAGE sql AS $$ SELECT 2 $$;\n\
         CREATE SCHEMA other;\n\
         CREATE TABLE other.t (id int);\n\
         ALTER TABLE users ADD CONSTRAINT users_email_len CHECK (length(email) > 0) NOT VALID;\n",
    );
    let r = env.check(&v1(), None);
    let objects = drift_objects(&r);
    for want in [
        "column public.users.email",
        "sequence public.s",
        "function public.g()",
        "schema other",
        "table other.t",
        "column other.t.id",
    ] {
        assert!(
            objects.contains(&want.to_owned()),
            "{want} missing in {objects:?}"
        );
    }
    let d = drift(&r).unwrap();
    let email = d
        .iter()
        .find(|o| o.object == "column public.users.email")
        .unwrap();
    assert!(
        email
            .only_after_migrations
            .iter()
            .any(|l| l.contains("'x'")),
        "{email:?}"
    );
    assert_eq!(email.only_in_schema.len(), 1, "{email:?}");
    let text = r
        .failures
        .iter()
        .find(|f| f.id() == "replay-drift")
        .unwrap()
        .to_string();
    assert!(
        text.contains("users_email_len") && text.contains("only after migrations:"),
        "{text}"
    );
    // sorted
    let mut sorted = objects.clone();
    sorted.sort();
    assert_eq!(objects, sorted);
}

#[test]
fn drift_on_an_added_enum_label() {
    let Some(env) = env() else { return };
    let m: Model = schema! {
        enum mood { "a", "b" }
        table users { id: bigint().primary_key(), m: mood(), }
    };
    env.generate("init", &m);
    env.write("0002_label", "ALTER TYPE public.mood ADD VALUE 'c';");
    let r = env.check(&m, None);
    let d = drift(&r).unwrap_or_else(|| panic!("{:?}", r.failures));
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].object, "enum public.mood");
    assert!(d[0].only_after_migrations[0].contains("a|b|c"), "{d:?}");
    assert!(d[0].only_in_schema[0].contains("[a|b]"), "{d:?}");
}

#[test]
fn extension_owned_objects_are_not_listed() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write("0002_ext", "CREATE EXTENSION IF NOT EXISTS pg_trgm;");
    let r = env.check(&v1(), None);
    assert_eq!(drift_objects(&r), ["extension pg_trgm"]);
}

#[test]
fn changes_the_catalog_cannot_see_or_that_cancel_out_pass() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_comments",
        "COMMENT ON TABLE users IS 'people';\nCOMMENT ON COLUMN users.email IS 'login';",
    );
    env.write(
        "0003_tmp",
        "CREATE TABLE tmp (id int);\nCREATE SEQUENCE tmp_seq;\nCREATE SCHEMA scratchy;",
    );
    env.write(
        "0004_untmp",
        "-- diesel-kit: allow ban-drop-table -- temporary\nDROP TABLE tmp;\nDROP SEQUENCE tmp_seq;\nDROP SCHEMA scratchy;",
    );
    env.write("0005_dk", "CREATE TABLE diesel_kit.extra (id int);");
    let r = env.check(&v1(), None);
    assert!(drift(&r).is_none(), "{:?}", r.failures);
}

#[test]
fn whitespace_inside_function_bodies_is_not_drift() {
    let Some(env) = env() else { return };
    let m: Model = schema! {
        table users { id: bigint().primary_key(), email: text().not_null(), }
        raw f { kind = function, create = "CREATE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT   1 $$", drop = "DROP FUNCTION public.f()" }
    };
    env.generate("init", &m);
    env.write(
        "0002_reformat",
        "CREATE OR REPLACE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT\n\t1 $$;",
    );
    let r = env.check(&m, None);
    assert!(drift(&r).is_none(), "{:?}", r.failures);
    // a real body change is drift
    env.write(
        "0003_change",
        "CREATE OR REPLACE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT 2 $$;",
    );
    assert_eq!(drift_objects(&env.check(&m, None)), ["function public.f()"]);
}

#[test]
fn weird_identifiers_are_named_whole_in_drift() {
    // ObjectDrift.object is `kind schema.name` with PostgreSQL-quoted identifiers: a name with spaces must not be cut, nor merged with another one
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_weird",
        "CREATE TABLE \"my table\" (id int);\nCREATE TABLE \"my other\" (id int);\n\
         CREATE TABLE \"select\" (\"ñandú 🦀\" text, \"we\"\"ird\" int);\nCREATE TABLE \"ﺵﺱ\" (id int);",
    );
    let r = env.check(&v1(), None);
    let objects = drift_objects(&r);
    for want in [
        r#"table public."select""#,
        r#"column public."select"."ñandú 🦀""#,
        r#"column public."select"."we""ird""#,
        r#"table public."ﺵﺱ""#,
        r#"table public."my table""#,
        r#"table public."my other""#,
    ] {
        assert!(
            objects.contains(&want.to_owned()),
            "{want} missing in {objects:?}"
        );
    }
}

// ---- scale and determinism ---------------------------------------------------------------------------------------------

#[test]
fn two_hundred_tables_check_in_reasonable_time() {
    let Some(env) = env() else { return };
    let mut m = Model::new();
    for i in 0..200 {
        m = m.with_table(
            Table::new(ObjectName::public(format!("t{i:03}")))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .column(Column::new("name", SqlType::Text))
                .column(
                    Column::new("n", SqlType::Integer)
                        .not_null()
                        .default_sql("0"),
                )
                .primary_key(PrimaryKey::new(["id"])),
        );
    }
    env.generate("init", &m);
    let t = Instant::now();
    let r = env.check(&m, None);
    assert!(r.is_ok(), "{:?}", r.failures);
    assert!(t.elapsed() < Duration::from_secs(60), "{:?}", t.elapsed());
}

#[test]
fn same_inputs_give_the_same_report() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_hand",
        "CREATE TABLE z (id int);\nCREATE TABLE a (id int);\nCREATE INDEX users_email_idx ON users (email);\nALTER TABLE users ADD COLUMN q int;",
    );
    let a = env.check(&v2(), None);
    let b = env.check(&v2(), None);
    assert_eq!(a, b);
    let text = |r: &CheckReport| {
        r.failures
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(text(&a), text(&b));
    assert_eq!(
        ids(&a),
        [
            "schema-not-generated",
            "dangerous-migration",
            "replay-drift"
        ]
    );
}
