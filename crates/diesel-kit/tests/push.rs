//! `push` (`docs/push.md`) against a real PostgreSQL: converges, is idempotent, and its safeguards hold. Runs only with
//! `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for `postgres`>`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "tests"
)]

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use diesel_kit::push::{Options, PushError, push};
use diesel_kit::{Model, catalog, generate, migrate, schema};
use postgres::{Client, Config, NoTls};

#[allow(clippy::too_many_lines, reason = "generated")]
mod pulled {
    include!("fixtures/pull_realworld.rs");
}

const FIXTURE_SQL: &str = include_str!("fixtures/pull_realworld.sql");

static N: AtomicUsize = AtomicUsize::new(0);
/// One test at a time: one checks that no `dk_push_*` scratch database is left.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn server() -> Option<(std::sync::MutexGuard<'static, ()>, Config)> {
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
    Some((
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        config,
    ))
}

/// A database, dropped with the value.
struct Db {
    admin: Client,
    name: String,
    client: Client,
}

fn db(config: &Config) -> Db {
    let name = format!(
        "dk_pushtest_{}_{}",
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

fn dump(client: &mut Client) -> Vec<String> {
    let mut v: Vec<String> = catalog::dump(client)
        .unwrap()
        .into_iter()
        .filter(|l| !catalog::is_drift(l))
        .collect();
    v.sort();
    v
}

/// The catalog of `schema` rendered into an empty database.
fn fresh_dump(config: &Config, schema: &Model) -> Vec<String> {
    let mut fresh = db(config);
    if let Some(m) = generate::plan(None, schema, None).unwrap() {
        fresh
            .client
            .batch_execute(&format!("BEGIN; {} COMMIT;", m.sql))
            .unwrap();
    }
    dump(&mut fresh.client)
}

fn push_ok(db: &mut Db, config: &Config, schema: &Model, o: &Options) -> bool {
    push(&mut db.client, config, schema, None, o)
        .unwrap()
        .is_some()
}

fn v1() -> Model {
    schema! {
        schema billing;
        enum billing.invoice_status { "draft", "issued", "paid" }
        table billing.invoices {
            id: bigint().primary_key().identity_always(),
            number: varchar(32).not_null(),
            status: billing.invoice_status().not_null().default("draft"),
            total_cents: bigint().not_null().default(0),
            tags: text().array().not_null().default_sql("'{}'"),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            deleted_at: timestamptz(3),
            index("invoices_open_idx", [created_at.desc()]).where_sql("deleted_at IS NULL"),
            check("invoices_total_positive", "total_cents >= 0"),
        }
    }
}

/// `v1` plus a nullable column, an index and a table: nothing dangerous.
fn v2() -> Model {
    schema! {
        schema billing;
        enum billing.invoice_status { "draft", "issued", "paid", "void" }
        table billing.invoices {
            id: bigint().primary_key().identity_always(),
            number: varchar(32).not_null(),
            status: billing.invoice_status().not_null().default("draft"),
            total_cents: bigint().not_null().default(0),
            tags: text().array().not_null().default_sql("'{}'"),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            deleted_at: timestamptz(3),
            note: text(),
            index("invoices_open_idx", [created_at.desc()]).where_sql("deleted_at IS NULL"),
            index("invoices_number_idx", [number]),
            check("invoices_total_positive", "total_cents >= 0"),
        }
        table billing.payments {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            invoice_id: bigint().not_null().references(billing.invoices.id).on_delete(cascade),
        }
    }
}

#[test]
fn converges_from_empty_and_a_second_push_does_nothing() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let mut target = db(&config);
    assert!(push_ok(&mut target, &config, &v1(), &Options::default()));
    // PostgreSQL rewrites the default and the check: still nothing to do
    assert!(!push_ok(&mut target, &config, &v1(), &Options::default()));
    assert_eq!(dump(&mut target.client), fresh_dump(&config, &v1()));
    assert!(push_ok(&mut target, &config, &v2(), &Options::default()));
    assert!(!push_ok(&mut target, &config, &v2(), &Options::default()));
    assert_eq!(dump(&mut target.client), fresh_dump(&config, &v2()));
}

#[test]
fn the_real_world_fixture_is_a_no_op_on_its_own_database_and_converges_from_empty() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let schema = pulled::schema();
    let mut own = db(&config);
    own.client.batch_execute(FIXTURE_SQL).unwrap();
    let r = push(&mut own.client, &config, &schema, None, &Options::default()).unwrap();
    assert!(r.is_none(), "{}", r.unwrap().sql);
    let mut empty = db(&config);
    assert!(push_ok(&mut empty, &config, &schema, &Options::default()));
    assert!(!push_ok(&mut empty, &config, &schema, &Options::default()));
}

#[test]
fn destructive_changes_need_confirmation_and_nothing_runs_without_it() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let mut target = db(&config);
    push_ok(&mut target, &config, &v2(), &Options::default());
    target
        .client
        .batch_execute("INSERT INTO billing.invoices (number) VALUES ('A-1')")
        .unwrap();
    let before = dump(&mut target.client);
    // v1 drops a column, an index, a table and an enum label
    let r = push(
        &mut target.client,
        &config,
        &v1(),
        None,
        &Options::default(),
    );
    let Err(PushError::Destructive { sql, statements }) = r else {
        panic!("{r:?}")
    };
    assert_eq!(
        statements,
        [
            // removing the label `void` recreates the enum: rows with it would fail the cast
            "ALTER TYPE \"billing\".\"invoice_status\" RENAME TO \"invoice_status__dk_old\";",
            "ALTER TABLE \"billing\".\"invoices\" DROP COLUMN \"note\";",
            "ALTER TABLE \"billing\".\"invoices\" ALTER COLUMN \"status\" SET DATA TYPE \"billing\".\"invoice_status\" USING \"status\"::text::\"billing\".\"invoice_status\";",
            "DROP TABLE \"billing\".\"payments\";",
        ],
        "{sql}"
    );
    assert_eq!(dump(&mut target.client), before);
    assert!(push_ok(
        &mut target,
        &config,
        &v1(),
        &Options::default().allow_destructive(true)
    ));
    assert_eq!(dump(&mut target.client), fresh_dump(&config, &v1()));
    let rows: i64 = target
        .client
        .query_one("SELECT count(*) FROM billing.invoices", &[])
        .unwrap()
        .get(0);
    assert_eq!(rows, 1);
}

#[test]
fn a_database_with_migrations_is_refused_unless_forced() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let mut target = db(&config);
    let dir = std::env::temp_dir().join(format!("diesel-kit-push-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    generate::generate(&dir, "init", &v1(), None).unwrap();
    migrate::migrate(&mut target.client, &dir, &migrate::Options::default()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let before = dump(&mut target.client);
    let r = push(
        &mut target.client,
        &config,
        &v2(),
        None,
        &Options::default(),
    );
    assert!(
        matches!(&r, Err(PushError::HasMigrations { applied }) if applied == &["0001_init"]),
        "{r:?}"
    );
    assert_eq!(dump(&mut target.client), before);
    assert!(push_ok(
        &mut target,
        &config,
        &v2(),
        &Options::default().force(true)
    ));
    // diesel_kit's own table is never touched
    let rows: i64 = target
        .client
        .query_one("SELECT count(*) FROM diesel_kit.migrations", &[])
        .unwrap()
        .get(0);
    assert_eq!(rows, 1);
}

#[test]
fn renamed_from_keeps_the_data() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let mut target = db(&config);
    let old = schema! { table people { id: integer().primary_key(), full_name: text() } };
    let new = schema! {
        #[renamed_from = "people"]
        table persons { id: integer().primary_key(), name: text().renamed_from("full_name") }
    };
    push_ok(&mut target, &config, &old, &Options::default());
    target
        .client
        .batch_execute("INSERT INTO people VALUES (1, 'Ada')")
        .unwrap();
    let pushed = push(&mut target.client, &config, &new, None, &Options::default())
        .unwrap()
        .unwrap();
    assert!(!pushed.sql.contains("DROP TABLE"), "{}", pushed.sql);
    let name: String = target
        .client
        .query_one("SELECT name FROM persons WHERE id = 1", &[])
        .unwrap()
        .get(0);
    assert_eq!(name, "Ada");
}

#[test]
fn a_failing_push_rolls_back_and_drops_its_scratch_database() {
    let Some((_serial, config)) = server() else {
        return;
    };
    let mut target = db(&config);
    let old = schema! { table t { id: integer().primary_key(), a: integer() } };
    let new =
        schema! { table t { id: integer().primary_key(), a: integer().not_null(), b: text() } };
    push_ok(&mut target, &config, &old, &Options::default());
    target
        .client
        .batch_execute("INSERT INTO t VALUES (1, NULL)")
        .unwrap();
    let before = dump(&mut target.client);
    let r = push(
        &mut target.client,
        &config,
        &new,
        None,
        &Options::default().allow_destructive(true),
    );
    assert!(
        matches!(&r, Err(PushError::Db { sqlstate: Some(s), .. }) if s == "23502"),
        "{r:?}"
    );
    assert_eq!(dump(&mut target.client), before);
    let left: i64 = target
        .admin
        .query_one(
            "SELECT count(*) FROM pg_database WHERE datname LIKE 'dk\\_push\\_%'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(left, 0);
}
