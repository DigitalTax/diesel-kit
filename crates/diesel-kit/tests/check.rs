//! `check` (`docs/check.md`): one test per failure id and a clean pass. The PostgreSQL ones run only with
//! `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use diesel_kit::check::{Failure, Options, check};
use diesel_kit::{Model, generate, migrate, schema};
use postgres::{Client, Config, NoTls};

static N: AtomicUsize = AtomicUsize::new(0);

/// Tests count the scratch databases of the whole server, so they run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Env {
    _serial: std::sync::MutexGuard<'static, ()>,
    config: Config,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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
    let dir = std::env::temp_dir().join(format!(
        "dk-check-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Some(Env {
        _serial: SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        config,
        dir,
    })
}

impl Env {
    fn admin(&self) -> Client {
        self.config.connect(NoTls).unwrap()
    }

    fn scratch_dbs(&self) -> i64 {
        self.admin()
            .query_one(
                "SELECT count(*) FROM pg_database WHERE datname LIKE 'dk\\_check\\_%'",
                &[],
            )
            .unwrap()
            .get(0)
    }

    fn generate(&self, name: &str, model: &Model) {
        generate::generate(&self.dir, name, model, None)
            .unwrap()
            .unwrap();
    }

    /// A hand-written migration (no snapshot).
    fn write(&self, name: &str, sql: &str) {
        let d = self.dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("migration.sql"), sql).unwrap();
    }

    fn check(&self, model: &Model, target: Option<&mut Client>) -> diesel_kit::check::CheckReport {
        check(&self.config, &self.dir, model, target, &Options::default()).unwrap()
    }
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

fn ids(r: &diesel_kit::check::CheckReport) -> Vec<&'static str> {
    r.failures.iter().map(Failure::id).collect()
}

#[test]
fn clean_project_passes_and_leaves_no_scratch_database() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let r = env.check(&v1(), None);
    assert!(r.is_ok(), "{:?}", r.failures);
    assert_eq!(env.scratch_dbs(), 0);
}

#[test]
fn schema_not_generated() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    let r = env.check(&v2(), None);
    // the migrations do not produce the new column either
    assert_eq!(ids(&r), ["schema-not-generated", "replay-drift"]);
    let text = r.failures[0].to_string();
    assert!(
        text.contains("diesel-kit generate") && text.contains("ADD COLUMN"),
        "{text}"
    );
}

#[test]
fn dangerous_migration() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.generate("add_name", &v2());
    env.generate("drop_name", &v1());
    let r = env.check(&v1(), None);
    assert_eq!(ids(&r), ["dangerous-migration"]);
    let text = r.failures[0].to_string();
    assert!(
        text.contains("0003_drop_name")
            && text.contains("ban-drop-column")
            && text.contains("allow"),
        "{text}"
    );
    // acknowledged: passes
    let f = env.dir.join("0003_drop_name/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(
        &f,
        format!("-- diesel-kit: allow ban-drop-column -- unused\n{sql}"),
    )
    .unwrap();
    assert!(env.check(&v1(), None).is_ok());
}

#[test]
fn lint_invalid() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_bad",
        "-- diesel-kit: allow nonsense -- why\nSELECT 1;",
    );
    assert!(ids(&env.check(&v1(), None)).contains(&"lint-invalid"));
}

#[test]
fn replay_drift_from_hand_written_sql() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write(
        "0002_hand",
        "CREATE INDEX users_email_idx ON users (email);\nALTER TABLE users ADD COLUMN extra int;",
    );
    let r = env.check(&v1(), None);
    // the non-concurrent index is also a dangerous statement
    assert_eq!(ids(&r), ["dangerous-migration", "replay-drift"]);
    let Failure::ReplayDrift { objects } = &r.failures[1] else {
        panic!()
    };
    let names: Vec<_> = objects.iter().map(|o| o.object.as_str()).collect();
    assert_eq!(
        names,
        ["column public.users.extra", "index public.users_email_idx"]
    );
    assert!(
        objects
            .iter()
            .all(|o| !o.only_after_migrations.is_empty() && o.only_in_schema.is_empty())
    );
    assert_eq!(env.scratch_dbs(), 0);
}

#[test]
fn replay_drift_when_the_schema_has_more() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    // the snapshot says v2 but the migration does nothing
    let m = generate::plan(
        diesel_kit::generate::latest_snapshot(&env.dir)
            .unwrap()
            .as_ref()
            .map(|l| &l.snapshot),
        &v2(),
        None,
    )
    .unwrap()
    .unwrap();
    env.write("0002_noop", "SELECT 1;");
    m.snapshot
        .write(env.dir.join("0002_noop/snapshot.json"))
        .unwrap();
    let r = env.check(&v2(), None);
    assert_eq!(ids(&r), ["replay-drift"]);
    let Failure::ReplayDrift { objects } = &r.failures[0] else {
        panic!()
    };
    assert!(
        objects
            .iter()
            .all(|o| o.only_after_migrations.is_empty() && !o.only_in_schema.is_empty())
    );
}

#[test]
fn replay_failed_skips_drift_and_drops_scratch() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.write("0002_broken", "ALTER TABLE nope ADD COLUMN x int;");
    let r = env.check(&v1(), None);
    assert_eq!(ids(&r), ["replay-failed"]);
    let text = r.failures[0].to_string();
    assert!(
        text.contains("0002_broken") && text.contains("nope"),
        "{text}"
    );
    assert_eq!(r.notes.len(), 1);
    assert_eq!(env.scratch_dbs(), 0);
}

#[test]
fn applied_edited_and_missing_without_writing_the_target() {
    let Some(env) = env() else { return };
    env.generate("init", &v1());
    env.generate("add_name", &v2());
    let name = format!(
        "dk_check_target_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    env.admin()
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let mut cfg = env.config.clone();
    cfg.dbname(&name);
    let mut target = cfg.connect(NoTls).unwrap();
    migrate::migrate(&mut target, &env.dir, &migrate::Options::default()).unwrap();

    let before: i64 = target
        .query_one("SELECT count(*) FROM diesel_kit.migrations", &[])
        .unwrap()
        .get(0);
    assert!(env.check(&v2(), Some(&mut target)).is_ok());

    let f = env.dir.join("0001_init/migration.sql");
    let sql = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{sql}\n-- edited")).unwrap();
    assert_eq!(
        ids(&env.check(&v2(), Some(&mut target))),
        ["applied-edited"]
    );
    std::fs::write(&f, sql).unwrap();

    std::fs::remove_dir_all(env.dir.join("0002_add_name")).unwrap();
    let r = env.check(&v1(), Some(&mut target));
    assert_eq!(ids(&r), ["applied-missing"]);
    assert!(r.failures[0].to_string().contains("0002_add_name"));

    let after: i64 = target
        .query_one("SELECT count(*) FROM diesel_kit.migrations", &[])
        .unwrap()
        .get(0);
    assert_eq!(before, after);
    drop(target);
    env.admin()
        .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .unwrap();
}

#[test]
fn every_failure_has_a_stable_id_and_message() {
    let all = [
        Failure::SchemaNotGenerated { changes: vec![] },
        Failure::DangerousMigration { statements: vec![] },
        Failure::LintInvalid {
            message: "m".into(),
        },
        Failure::ReplayFailed {
            migration: None,
            message: "m".into(),
        },
        Failure::ReplayDrift { objects: vec![] },
        Failure::AppliedEdited { name: "n".into() },
        Failure::AppliedMissing { name: "n".into() },
    ];
    for f in &all {
        assert!(f.to_string().starts_with(&format!("{}: ", f.id())));
    }
}
