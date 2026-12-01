//! `pull` (`docs/pull.md`): a database -> `Model` -> Rust -> the same `Model`, and back to the same database. The
//! PostgreSQL tests run only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for
//! `postgres`>`; the offline ones check the committed output of `to_rust` for the fixture database
//! (`DIESEL_KIT_BLESS=1` rewrites it).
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

use diesel_kit::catalog;
use diesel_kit::pull::{self, Options, PullError};
use diesel_kit::snapshot::Snapshot;
use diesel_kit::{Model, generate, migrate};
use postgres::{Client, Config, NoTls};

/// The Rust `to_rust` wrote for the fixture database, compiled by the macro.
#[allow(clippy::too_many_lines, reason = "generated")]
mod pulled {
    include!("fixtures/pull_realworld.rs");
}

const FIXTURE_SQL: &str = include_str!("fixtures/pull_realworld.sql");
const FIXTURE_RS: &str = include_str!("fixtures/pull_realworld.rs");

static N: AtomicUsize = AtomicUsize::new(0);
/// The tests share one server and one role.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture_rs_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pull_realworld.rs")
}

struct Server {
    _serial: std::sync::MutexGuard<'static, ()>,
    config: Config,
}

fn server() -> Option<Server> {
    let container = std::env::var("DIESEL_KIT_PG_CONTAINER")
        .ok()
        .filter(|c| !c.is_empty());
    let Some(container) = container else {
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
    Some(Server {
        _serial: SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        config,
    })
}

/// A scratch database, dropped with the value.
struct Db {
    admin: Client,
    name: String,
    client: Client,
}

impl Server {
    fn db(&self) -> Db {
        let name = format!(
            "dk_pull_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        let mut admin = self.config.connect(NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE \"{name}\""))
            .unwrap();
        let client = self.config.clone().dbname(&name).connect(NoTls).unwrap();
        Db {
            admin,
            name,
            client,
        }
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

fn dump(client: &mut Client) -> Vec<String> {
    catalog::dump(client)
        .unwrap()
        .into_iter()
        .filter(|l| !catalog::is_drift(l))
        .collect()
}

fn pulled_fixture(server: &Server) -> (Db, Model) {
    let mut db = server.db();
    db.client.batch_execute(FIXTURE_SQL).unwrap();
    let model = pull::introspect(&mut db.client, &Options::default()).unwrap();
    (db, model)
}

#[test]
fn the_committed_rust_is_what_to_rust_writes_for_what_it_compiles_to() {
    let model = pulled::schema();
    assert!(model.validate().is_ok(), "{:?}", model.validate());
    assert_eq!(pull::to_rust(&model), FIXTURE_RS);
}

#[test]
fn round_trip_database_model_rust_model_database() {
    let Some(server) = server() else { return };
    let (mut original, model) = pulled_fixture(&server);
    model.validate().unwrap();

    // The committed Rust is what PostgreSQL 16 deparses (other majors print some expressions differently), so the
    // comparison with it only runs there; the rest of the round trip runs everywhere.
    let major: i32 = original
        .client
        .query_one(
            "SELECT current_setting('server_version_num')::int / 10000",
            &[],
        )
        .unwrap()
        .get(0);
    let snapshot = Snapshot::new(&model, None).unwrap();
    if major == 16 {
        let rust = pull::to_rust(&model);
        if std::env::var("DIESEL_KIT_BLESS").is_ok_and(|v| v == "1") {
            std::fs::write(fixture_rs_path(), &rust).unwrap();
        }
        assert_eq!(
            rust, FIXTURE_RS,
            "run with DIESEL_KIT_BLESS=1 to rewrite tests/fixtures/pull_realworld.rs"
        );
        // The Rust the macro compiled is the model that was read, and `generate` finds nothing to do against it.
        assert_eq!(pulled::schema(), model);
        assert!(
            generate::plan(Some(&snapshot), &pulled::schema(), None)
                .unwrap()
                .is_none()
        );
    }
    // pull -> generate on the same database: nothing to do.
    assert!(
        generate::plan(Some(&snapshot), &model, None)
            .unwrap()
            .is_none()
    );

    // The model rendered into an empty database is the same database.
    let sql = generate::plan(None, &model, None).unwrap().unwrap().sql;
    let mut fresh = server.db();
    fresh
        .client
        .batch_execute(&sql)
        .unwrap_or_else(|e| panic!("{e}\n{sql}"));
    assert_eq!(dump(&mut fresh.client), dump(&mut original.client));
    assert_eq!(
        pull::introspect(&mut fresh.client, &Options::default()).unwrap(),
        model
    );
}

#[test]
fn pull_writes_a_baseline_that_migrate_records_without_changing_the_database() {
    let Some(server) = server() else { return };
    let mut db = server.db();
    db.client.batch_execute(FIXTURE_SQL).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "dk-pull-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let (schema_file, migrations) = (dir.join("src/schema_def.rs"), dir.join("migrations"));

    let pulled = pull::pull(
        &mut db.client,
        &schema_file,
        &migrations,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&schema_file).unwrap(),
        pull::to_rust(&pulled.model)
    );
    assert_eq!(pulled.baseline, migrations.join("0000_pull"));
    assert!(pulled.baseline.join("snapshot.json").is_file());

    // never overwrites, never joins an existing history
    assert!(matches!(
        pull::pull(
            &mut db.client,
            &schema_file,
            dir.join("other"),
            &Options::default()
        ),
        Err(PullError::SchemaFileExists(_))
    ));
    assert!(matches!(
        pull::pull(
            &mut db.client,
            dir.join("again.rs"),
            &migrations,
            &Options::default()
        ),
        Err(PullError::HasHistory(_))
    ));

    // the model that was written generates nothing new
    assert!(
        generate::generate(&migrations, "after_pull", &pulled.model, None)
            .unwrap()
            .is_none()
    );

    // migrate records the baseline and leaves the database as it was
    let before = dump(&mut db.client);
    let report =
        migrate::migrate(&mut db.client, &migrations, &migrate::Options::default()).unwrap();
    assert_eq!(report.applied.len(), 1);
    assert_eq!(report.applied[0].name, "0000_pull");
    assert_eq!(dump(&mut db.client), before);
    assert!(
        migrate::status(&mut db.client, &migrations)
            .unwrap()
            .pending
            .is_empty()
    );

    // and the next change is numbered after the baseline
    let mut next = pulled.model.clone();
    next.schemas.push("extra".to_owned());
    let made = generate::generate(&migrations, "add_extra", &next, None)
        .unwrap()
        .unwrap();
    assert!(made.path.ends_with("0001_add_extra"));
    migrate::migrate(&mut db.client, &migrations, &migrate::Options::default()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn what_the_model_cannot_hold_is_an_error_naming_it() {
    let Some(server) = server() else { return };
    let mut db = server.db();
    db.client
        .batch_execute("CREATE TABLE events (at date, n integer) PARTITION BY RANGE (at)")
        .unwrap();
    match pull::introspect(&mut db.client, &Options::default()) {
        Err(PullError::Unsupported { object, .. }) => assert_eq!(object, "public.events"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        pull::introspect(&mut db.client, &Options::default().schemas(["nope"])),
        Err(PullError::UnknownSchema(_))
    ));
}
