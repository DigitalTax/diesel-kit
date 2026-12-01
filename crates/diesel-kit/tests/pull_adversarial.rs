//! Issue #10 (`pull`) attacked from the contract (`docs/pull.md`, `docs/migrate.md` `mark_applied`): the round trip
//! database -> model -> Rust -> model -> database on hand-written and seeded random databases, every `Unsupported`
//! case, nothing dropped silently, the `schemas` option, read-only pulls, the file layer and `mark_applied`.
//!
//! The PostgreSQL tests run only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth
//! for `postgres`>`. `DIESEL_KIT_BLESS=1` rewrites the two committed `to_rust` outputs (`tests/fixtures/pull_hostile.rs`
//! from PostgreSQL 16, `tests/fixtures/pull_adversarial_model.rs` offline); the tests then check that the macro compiles
//! them back to the same model.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    clippy::format_push_string,
    clippy::cast_possible_truncation,
    reason = "tests"
)]

mod generate_support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use diesel_kit::catalog;
use diesel_kit::generate;
use diesel_kit::migrate::{self, MigrateError};
use diesel_kit::model::{
    Check, Column, Deferral, Enum, ForeignKey, IndexColumn, IndexMethod, NullsOrder, ObjectName,
    PrimaryKey, ReferentialAction, Sequence, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::pull::{self, BASELINE_FOLDER, BASELINE_HEADER, Options, PullError};
use diesel_kit::snapshot::Snapshot;
use diesel_kit::{Model, model::Index};
use postgres::{Client, Config, NoTls};

#[allow(clippy::too_many_lines, reason = "generated")]
mod hostile_rs {
    include!("fixtures/pull_hostile.rs");
}
#[allow(clippy::too_many_lines, reason = "generated")]
mod model_rs {
    include!("fixtures/pull_adversarial_model.rs");
}

const HOSTILE_SQL: &str = include_str!("fixtures/pull_hostile.sql");
const REALWORLD_SQL: &str = include_str!("fixtures/pull_realworld.sql");

fn bless() -> bool {
    std::env::var("DIESEL_KIT_BLESS").is_ok_and(|v| v == "1")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

// ---- harness (same connection scheme as tests/pull.rs) ------------------------------------------------------------

static N: AtomicUsize = AtomicUsize::new(0);
/// The tests share one server and cluster-wide roles.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

struct Db {
    admin: Client,
    name: String,
    client: Client,
}

impl Server {
    fn db(&self) -> Db {
        let name = format!(
            "dk_pulladv_{}_{}",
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

    fn db_with(&self, sql: &str) -> Db {
        let mut db = self.db();
        db.client
            .batch_execute(sql)
            .unwrap_or_else(|e| panic!("fixture: {e:?}\n{sql}"));
        db
    }

    fn connect(&self, db: &Db) -> Client {
        self.config.clone().dbname(&db.name).connect(NoTls).unwrap()
    }

    fn major(db: &mut Db) -> i32 {
        db.client
            .query_one(
                "SELECT current_setting('server_version_num')::int / 10000",
                &[],
            )
            .unwrap()
            .get(0)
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

fn dump(client: &mut Client) -> BTreeSet<String> {
    catalog::dump(client)
        .unwrap()
        .into_iter()
        .filter(|l| !catalog::is_drift(l))
        .collect()
}

/// What `catalog::dump` does not look at but `docs/pull.md` says is read (domains, table options, replica identity,
/// forced RLS, trigger state, view options, index options) or never names at all (statistics, collations, operators,
/// casts, text search configurations, conversions): one line each, owners left out, extension members left out.
const EXTRA: &str = r"
SELECT line FROM (
  SELECT 'domain ' || n.nspname || '.' || t.typname || ' ' || format_type(t.typbasetype, t.typtypmod)
         || ' coll=' || coalesce((SELECT collname FROM pg_collation WHERE oid = t.typcollation), '-')
         || ' nn=' || t.typnotnull || ' def=' || coalesce(pg_get_expr(t.typdefaultbin, 0), '')
         || ' ' || coalesce((SELECT string_agg(co.conname || ':' || pg_get_constraintdef(co.oid) || ':' || co.convalidated, ','
                                               ORDER BY co.conname) FROM pg_constraint co WHERE co.contypid = t.oid), '') AS line
    FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
   WHERE t.typtype = 'd' AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
     AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_type'::regclass AND x.objid = t.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'rel ' || n.nspname || '.' || c.relname || ' kind=' || c.relkind::text || ' opts=' || coalesce(c.reloptions::text, '')
         || ' ri=' || c.relreplident::text || ' force=' || c.relforcerowsecurity || ' rls=' || c.relrowsecurity
         || ' acl=' || coalesce(c.relacl::text, '') || ' persist=' || c.relpersistence::text
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'v', 'm', 'i', 'p', 'f') AND n.nspname NOT LIKE 'pg\_%'
     AND n.nspname NOT IN ('information_schema', 'diesel_kit')
     AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_class'::regclass AND x.objid = c.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'trigger ' || t.tgrelid::regclass::text || ' ' || t.tgname || ' enabled=' || t.tgenabled::text
    FROM pg_trigger t WHERE NOT t.tgisinternal
  UNION ALL
  SELECT 'statistics ' || s.stxnamespace::regnamespace::text || '.' || s.stxname || ' ' || pg_get_statisticsobjdef(s.oid)
    FROM pg_statistic_ext s
  UNION ALL
  SELECT 'collation ' || c.collnamespace::regnamespace::text || '.' || c.collname FROM pg_collation c
   WHERE c.oid >= 16384 AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_collation'::regclass AND x.objid = c.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'operator ' || o.oprnamespace::regnamespace::text || '.' || o.oprname || '(' || o.oprleft::regtype::text || ','
         || o.oprright::regtype::text || ')' FROM pg_operator o
   WHERE o.oid >= 16384 AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_operator'::regclass AND x.objid = o.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'cast ' || c.castsource::regtype::text || '->' || c.casttarget::regtype::text FROM pg_cast c
   WHERE c.oid >= 16384 AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_cast'::regclass AND x.objid = c.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'tsconfig ' || c.cfgnamespace::regnamespace::text || '.' || c.cfgname FROM pg_ts_config c
   WHERE c.oid >= 16384 AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_ts_config'::regclass AND x.objid = c.oid AND x.deptype = 'e')
  UNION ALL
  SELECT 'conversion ' || c.connamespace::regnamespace::text || '.' || c.conname FROM pg_conversion c WHERE c.oid >= 16384
) y ORDER BY 1";

fn extra(client: &mut Client) -> BTreeSet<String> {
    client
        .query(EXTRA, &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// Every catalog line of both kinds.
fn full(client: &mut Client) -> BTreeSet<String> {
    let mut all = dump(client);
    all.extend(extra(client));
    all
}

/// The documented differences of a rendered database (`docs/pull.md`): a `serial` column's sequence is standalone, so
/// it shows up as a `sequence` line the source does not have; a sequence's type is not modelled (only its bounds); the
/// order of the entries of an ACL is not meaningful. Nothing else.
fn normalize(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("sequence ") {
        let mut words: Vec<&str> = rest.split(' ').collect();
        if words.len() > 1 {
            words[1] = "<type>";
        }
        return format!("sequence {}", words.join(" "));
    }
    if let Some(start) = line.find("acl={") {
        let end = start + line[start..].find('}').unwrap();
        let mut items: Vec<&str> = line[start + 5..end].split(',').collect();
        items.sort_unstable();
        return format!(
            "{}acl={{{}}}{}",
            &line[..start],
            items.join(","),
            &line[end + 1..]
        );
    }
    line.to_owned()
}

fn same_database(source: &BTreeSet<String>, rendered: &BTreeSet<String>, what: &str) {
    let seq_name = |l: &str| l.split(' ').nth(1).map(str::to_owned);
    let source_seqs: BTreeSet<_> = source
        .iter()
        .filter(|l| l.starts_with("sequence "))
        .filter_map(|l| seq_name(l))
        .collect();
    let source: BTreeSet<String> = source.iter().map(|l| normalize(l)).collect();
    let rendered: BTreeSet<String> = rendered.iter().map(|l| normalize(l)).collect();
    let only_source: Vec<&String> = source.difference(&rendered).collect();
    let only_rendered: Vec<&String> = rendered
        .difference(&source)
        .filter(|l| {
            !(l.starts_with("sequence ") && seq_name(l).is_some_and(|n| !source_seqs.contains(&n)))
        })
        .collect();
    assert!(
        only_source.is_empty() && only_rendered.is_empty(),
        "{what}: the database rendered from the pulled model differs\n only in the source: {only_source:#?}\n only in the rendered one: {only_rendered:#?}"
    );
}

/// Applies `sql` the way `migrate` does (one transaction).
fn apply(client: &mut Client, sql: &str) -> Result<(), String> {
    let mut tx = client.transaction().map_err(|e| e.to_string())?;
    tx.batch_execute(sql).map_err(|e| {
        e.as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned())
    })?;
    tx.commit().map_err(|e| e.to_string())
}

/// The whole round-trip contract (`docs/pull.md`, "Round trip") for one source database:
/// introspect leaves the source unchanged and is deterministic; the model validates; `plan(snapshot, model)` is empty
/// (also through the JSON snapshot); the model rendered into an empty database is the same database (the documented
/// serial difference aside) and introspects to the same model.
fn round_trip(server: &Server, source: &mut Db, what: &str) -> Model {
    let before = full(&mut source.client);
    let model = pull::introspect(&mut source.client, &Options::default())
        .unwrap_or_else(|e| panic!("{what}: introspect: {e}"));
    assert_eq!(
        full(&mut source.client),
        before,
        "{what}: pull changed the source"
    );
    model
        .validate()
        .unwrap_or_else(|e| panic!("{what}: the pulled model is invalid: {e:?}"));
    let again = pull::introspect(&mut source.client, &Options::default()).unwrap();
    assert_eq!(again, model, "{what}: two reads differ");
    assert_eq!(pull::to_rust(&again), pull::to_rust(&model), "{what}");

    let snapshot = Snapshot::new(&model, None).unwrap();
    let left = generate::plan(Some(&snapshot), &model, None).unwrap();
    assert!(
        left.is_none(),
        "{what}: generate after pull: {:?}",
        left.map(|m| m.sql)
    );
    let json = std::env::temp_dir().join(format!(
        "dk-pulladv-snap-{}-{}.json",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    snapshot.write(&json).unwrap();
    let read = Snapshot::read(&json).unwrap();
    let _ = std::fs::remove_file(&json);
    assert!(
        generate::plan(Some(&read), &model, None).unwrap().is_none(),
        "{what}: generate after pull, through snapshot.json"
    );

    let sql = generate::plan(None, &model, None)
        .unwrap()
        .map(|m| m.sql)
        .unwrap_or_default();
    let mut fresh = server.db();
    apply(&mut fresh.client, &sql)
        .unwrap_or_else(|e| panic!("{what}: the baseline does not apply: {e}\n{sql}"));
    same_database(&before, &full(&mut fresh.client), what);
    let reread = pull::introspect(&mut fresh.client, &Options::default())
        .unwrap_or_else(|e| panic!("{what}: introspect of the rendered database: {e}"));
    assert_eq!(
        reread, model,
        "{what}: the rendered database pulls to another model"
    );
    model
}

fn round_trip_sql(server: &Server, sql: &str, what: &str) -> Model {
    let mut source = server.db_with(sql);
    round_trip(server, &mut source, what)
}

/// `introspect` refuses the database with `Unsupported` whose `object` contains `needle`, and `pull` writes nothing.
fn expect_unsupported(server: &Server, sql: &str, needle: &str) {
    let mut db = server.db_with(sql);
    match pull::introspect(&mut db.client, &Options::default()) {
        Err(PullError::Unsupported { object, reason }) => {
            assert!(
                object.contains(needle),
                "Unsupported names `{object}` ({reason}), expected it to name `{needle}`"
            );
            assert!(!reason.is_empty());
        }
        other => panic!("expected Unsupported naming {needle}, got {other:?}"),
    }
    let dir = tmp();
    let r = pull::pull(
        &mut db.client,
        dir.join("src/schema_def.rs"),
        dir.join("migrations"),
        &Options::default(),
    );
    assert!(matches!(r, Err(PullError::Unsupported { .. })), "{r:?}");
    assert!(
        !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(),
        "pull wrote files on failure"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Either `Unsupported`, or a round trip that keeps the object (`docs/pull.md`: never dropped silently). The failure
/// message, if any.
fn refused_or_kept(server: &Server, sql: &str, what: &str) -> Option<String> {
    let mut db = server.db_with(sql);
    match pull::introspect(&mut db.client, &Options::default()) {
        Err(PullError::Unsupported { .. }) => None,
        Err(e) => Some(format!("{what}: {e:?}")),
        Ok(_) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            round_trip(server, &mut db, what);
        }))
        .err()
        .map(|e| panic_text(&e)),
    }
}

fn panic_text(e: &Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

fn tmp() -> PathBuf {
    std::env::temp_dir().join(format!(
        "dk-pulladv {} ü {}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts() -> migrate::Options {
    migrate::Options::default()
}

// ---- offline: to_rust is the macro's syntax -----------------------------------------------------------------------

/// A model built by hand with every naming and text hazard `to_rust` must survive (Rust keywords, the macro's own
/// keywords, quotes, backslashes, control characters, `"#` sequences, BOM, unicode, RTL, combining marks).
fn hostile_model() -> Model {
    let s = "Ünï \"S\"";
    let names = [
        "type",
        "fn",
        "self",
        "Self",
        "crate",
        "super",
        "async",
        "await",
        "dyn",
        "abstract",
        "union",
        "r",
        "br",
        "_x",
        "__proto__",
        "constructor",
        "schema",
        "enum",
        "table",
        "sequence",
        "index",
        "primary_key",
        "unique",
        "check",
        "foreign_key",
        "raw",
        "references",
        "default_sql",
        "not_null",
        "array",
        "custom",
        "true1",
        "a\"b",
        "a\\b",
        "new\nline",
        "tab\there",
        "💸",
        "שלום",
        "e\u{301}",
        "1abc",
        " lead",
        "trail ",
        "UPPER",
        "a.b",
        "x\r",
    ];
    let mut t = Table::new(ObjectName::new(s, "t \"1\""))
        .column(Column::new("id", SqlType::BigInt).not_null());
    for (i, n) in names.iter().enumerate() {
        let ty = match i % 7 {
            0 => SqlType::Text,
            1 => SqlType::Enum(ObjectName::new(s, "Mood")),
            2 => SqlType::Enum(ObjectName::public("varbit")).array(),
            3 => SqlType::Custom("public.\"odd \"\"dom\"\"\"".to_owned()),
            4 => SqlType::Numeric {
                precision: None,
                scale: None,
            },
            5 => SqlType::Timestamp {
                precision: Some(0),
                with_time_zone: false,
            },
            _ => SqlType::Varchar(None),
        };
        let mut c = Column::new(*n, ty);
        if i % 5 == 0 {
            c = c.default_sql(format!("'\"#{i}\"##'::text"));
        }
        t = t.column(c);
    }
    t = t
        .primary_key(PrimaryKey::new(["id"]).named("pk \"#"))
        .unique(
            Unique::new(["type", "fn"])
                .named("type_fn_key2")
                .nulls_not_distinct(),
        )
        .check(Check::new("ck\"#", "(\"type\" <> '\"#\"##')"))
        .index(
            Index::new(
                "ix \"x\"",
                [
                    IndexColumn::column("self").desc().nulls(NullsOrder::First),
                    IndexColumn::expression("lower(\"Self\")").opclass("text_pattern_ops"),
                ],
            )
            .unique()
            .where_clause("(\"crate\" IS NOT NULL)")
            .include(["super"]),
        )
        .index(
            Index::new("hash", [IndexColumn::column("async")])
                .method(IndexMethod::Other("bloom".into())),
        )
        .foreign_key(
            ForeignKey::new(["await"], ObjectName::new("type", "self"), ["match"])
                .on_delete(ReferentialAction::SetDefault)
                .on_update(ReferentialAction::Cascade)
                .deferrable(Deferral::InitiallyImmediate),
        );
    t.rls_enabled = true;
    let target = Table::new(ObjectName::new("type", "self"))
        .column(Column::new("match", SqlType::Text).not_null())
        .primary_key(PrimaryKey::new(["match"]));
    Model::new()
        .with_schema(s)
        .with_schema("type")
        .with_enum(Enum::new(
            ObjectName::new(s, "Mood"),
            ["it's", "a \"q\"", "\"#", "comma, x", " ", "💸", "e\u{301}", "back\\slash", "nl\nx"],
        ))
        .with_enum(Enum::new(ObjectName::public("varbit"), ["a"]))
        .with_sequence(Sequence::new(ObjectName::new("type", "Seq \"1\"")).start(-5).increment(-1).cycle())
        .with_sequence(Sequence::new(ObjectName::public("big")).min_value(i64::MIN).max_value(i64::MAX).cache(i64::MAX))
        .with_table(target)
        .with_table(t)
        .with_object(
            SqlObject::new(
                ObjectName::new(s, "f(a integer, \"b\" text)"),
                SqlObjectKind::Function,
                "CREATE FUNCTION x() RETURNS text LANGUAGE sql AS $x$ SELECT '$$ \"# \"## \"### '::text $x$;\r\n\u{feff}-- bom\n\t-- tab",
            )
            .drop_sql("DROP FUNCTION x()")
            .depends_on([ObjectName::new(s, "t \"1\""), ObjectName::new("type", "Seq \"1\"")]),
        )
        .with_object(SqlObject::new(ObjectName::public("other"), SqlObjectKind::Other, "SELECT 1"))
}

#[test]
fn to_rust_of_a_hostile_model_compiles_back_to_it() {
    let model = hostile_model();
    model.validate().unwrap();
    let rust = pull::to_rust(&model);
    if bless() {
        std::fs::write(fixture("pull_adversarial_model.rs"), &rust).unwrap();
    }
    assert_eq!(
        rust,
        include_str!("fixtures/pull_adversarial_model.rs"),
        "run with DIESEL_KIT_BLESS=1"
    );
    // the macro reads it back to the model it came from
    assert_eq!(model_rs::schema(), model);
    assert_eq!(pull::to_rust(&model_rs::schema()), rust);
}

#[test]
fn to_rust_is_pure_and_deterministic() {
    let model = hostile_model();
    let a = pull::to_rust(&model);
    let b = pull::to_rust(&model.clone());
    assert_eq!(a, b);
    // a module that defines `schema()`
    assert!(a.contains("pub fn schema() -> diesel_kit::Model"));
    assert!(a.contains("diesel_kit::schema!"));
    // the empty model is a valid, empty definition
    let empty = pull::to_rust(&Model::new());
    assert!(empty.contains("diesel_kit::schema!"), "{empty}");
}

#[test]
fn the_baseline_constants_are_what_the_docs_say() {
    assert_eq!(BASELINE_FOLDER, "0000_pull");
    // a SQL comment only: every line starts with `--` or is empty
    assert!(
        BASELINE_HEADER
            .lines()
            .all(|l| l.is_empty() || l.starts_with("--")),
        "{BASELINE_HEADER}"
    );
    assert!(BASELINE_HEADER.contains("mark_applied"));
    assert_eq!(Options::default().schemas, Vec::<String>::new());
    assert_eq!(Options::default().schemas(["a", "b"]).schemas, ["a", "b"]);
}

// ---- round trips: hand-written databases ---------------------------------------------------------------------------

#[test]
fn hostile_names_and_types_round_trip_and_compile() {
    let Some(server) = server() else { return };
    let mut source = server.db_with(HOSTILE_SQL);
    let model = round_trip(&server, &mut source, "hostile");
    // enum labels in their sort order, not their creation order
    let mood = model
        .find_enum(&ObjectName::new("Ünï \"Schema\"", "mood"))
        .unwrap();
    assert_eq!(mood.values, ["first", "happy", "meh", "sad"]);
    let fnum = model.find_enum(&ObjectName::new("type", "fn")).unwrap();
    assert_eq!(fnum.values[9], "back\\slash");
    assert_eq!(fnum.values[8], "e\u{301}");
    // the Rust compiles back to the model (the committed text is PostgreSQL 16's deparse)
    if Server::major(&mut source) == 16 {
        let rust = pull::to_rust(&model);
        if bless() {
            std::fs::write(fixture("pull_hostile.rs"), &rust).unwrap();
        }
        assert_eq!(
            rust,
            include_str!("fixtures/pull_hostile.rs"),
            "run with DIESEL_KIT_BLESS=1"
        );
        assert_eq!(hostile_rs::schema(), model);
    }
}

#[test]
fn hostile_types_are_read_as_documented() {
    let Some(server) = server() else { return };
    let mut db = server.db_with(HOSTILE_SQL);
    let m = pull::introspect(&mut db.client, &Options::default()).unwrap();
    let t = m.find_table(&ObjectName::new("type", "self")).unwrap();
    let ty = |c: &str| t.find_column(c).unwrap().ty.clone();
    assert_eq!(
        ty("crate"),
        SqlType::Numeric {
            precision: None,
            scale: None
        }
    );
    assert_eq!(ty("super"), SqlType::Varchar(None));
    assert_eq!(ty("r"), SqlType::Varchar(Some(5)));
    assert_eq!(
        ty("async"),
        SqlType::Timestamp {
            precision: Some(0),
            with_time_zone: false
        }
    );
    assert_eq!(
        ty("fns"),
        SqlType::Enum(ObjectName::new("type", "fn")).array()
    );
    assert_eq!(ty("check"), SqlType::Char(Some(1)));
    assert!(t.find_column("match").unwrap().identity.is_some());
    assert!(t.find_column("doubled").unwrap().generated.is_some());
    let u = m
        .find_table(&ObjectName::new("Ünï \"Schema\"", "Tâble 💸"))
        .unwrap();
    assert_eq!(
        u.primary_key.as_ref().unwrap().columns,
        ["Key \"A\"", "key b"]
    );
    assert_eq!(
        u.find_column("amount").unwrap().ty,
        SqlType::Numeric {
            precision: Some(10),
            scale: Some(0)
        }
    );
    assert!(u.rls_enabled);
    // the cycle a -> b -> a is two typed foreign keys
    let fks: usize = m
        .tables
        .iter()
        .filter(|t| t.name.schema == "a.b")
        .map(|t| t.foreign_keys.len())
        .sum();
    assert_eq!(fks, 2);
    // three policies, as raw objects on the table
    let policies = m
        .objects
        .iter()
        .filter(|o| o.kind == SqlObjectKind::Policy)
        .count();
    assert_eq!(policies, 3);
}

#[test]
fn the_realworld_fixture_round_trips_on_this_major_too() {
    let Some(server) = server() else { return };
    round_trip_sql(&server, REALWORLD_SQL, "realworld");
}

#[test]
fn an_empty_database_pulls_to_an_empty_model() {
    let Some(server) = server() else { return };
    let mut db = server.db();
    let m = pull::introspect(&mut db.client, &Options::default()).unwrap();
    assert_eq!(m, Model::new());
    assert!(generate::plan(None, &m, None).unwrap().is_none());
}

#[test]
fn identity_both_kinds_on_every_integer_width() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TABLE a (s smallint GENERATED ALWAYS AS IDENTITY, i integer GENERATED BY DEFAULT AS IDENTITY,
                         b bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY);
         CREATE TABLE \"B \"\"x\"\"\" (id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY);",
        "identity",
    );
}

#[test]
fn serial_and_standalone_sequences_and_their_defaults() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE SEQUENCE shared START 10;
         CREATE SEQUENCE small AS smallint;
         CREATE SEQUENCE down INCREMENT -2;
         CREATE SEQUENCE int_desc AS integer INCREMENT -1;
         CREATE TABLE t (
           id serial PRIMARY KEY,
           big bigserial,
           tiny smallserial,
           a integer DEFAULT nextval('shared'),
           b bigint NOT NULL DEFAULT nextval('shared'::regclass) + 1,
           c smallint DEFAULT nextval('small')
         );",
        "sequences",
    );
    // owned sequences are standalone in the model (docs: OWNED BY is not modelled)
    assert!(m.sequences.iter().any(|s| s.name.name == "t_id_seq"));
    let small = m.sequences.iter().find(|s| s.name.name == "small").unwrap();
    assert_eq!(small.max_value, Some(i64::from(i16::MAX)));
}

#[test]
fn defaults_with_casts_functions_and_odd_literals() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TYPE s AS ENUM ('a''b', 'c');
         CREATE TABLE d (
           a integer DEFAULT '1'::integer,
           b numeric DEFAULT 'NaN',
           c numeric(12,2) DEFAULT -0.01,
           e text DEFAULT E'line\\nbreak',
           f text[] DEFAULT ARRAY['x', 'y''z'],
           g s DEFAULT 'a''b',
           h s[] DEFAULT '{c}',
           i timestamptz DEFAULT ((now() AT TIME ZONE 'Europe/Madrid') AT TIME ZONE 'UTC'),
           j date DEFAULT '2024-02-29',
           k jsonb DEFAULT '{\"__proto__\": {\"constructor\": null}}',
           l uuid DEFAULT md5(random()::text)::uuid,
           m boolean DEFAULT (1 > 0),
           n interval DEFAULT '1 day 00:00:01',
           o bigint DEFAULT 9223372036854775807,
           p smallint DEFAULT -32768,
           q varchar(3) DEFAULT 'ñ😀x',
           r double precision DEFAULT '-Infinity'
         );",
        "defaults",
    );
}

#[test]
fn generated_columns_referencing_several_columns() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TABLE g (
           a integer, b integer, \"C c\" text,
           s bigint GENERATED ALWAYS AS ((a::bigint + coalesce(b, 0)) * 100) STORED,
           t text GENERATED ALWAYS AS (upper(\"C c\") || '-' || a::text) STORED,
           u tsvector GENERATED ALWAYS AS (to_tsvector('simple'::regconfig, coalesce(\"C c\", ''))) STORED
         );",
        "generated",
    );
}

#[test]
fn foreign_keys_in_every_shape() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE SCHEMA other;
         CREATE TABLE p (a integer, b integer, c text DEFAULT 'x', PRIMARY KEY (a, b), UNIQUE (c));
         CREATE TABLE other.k (
           a integer, b integer, c text DEFAULT 'x', d integer,
           FOREIGN KEY (a, b) REFERENCES p ON DELETE SET NULL ON UPDATE NO ACTION,
           CONSTRAINT k_c FOREIGN KEY (c) REFERENCES p (c) ON DELETE SET DEFAULT ON UPDATE RESTRICT DEFERRABLE,
           CONSTRAINT k_self FOREIGN KEY (d) REFERENCES other.k (d) DEFERRABLE INITIALLY DEFERRED,
           UNIQUE (d)
         );
         CREATE TABLE \"long\" (x integer PRIMARY KEY, y integer REFERENCES \"long\" ON DELETE CASCADE);",
        "foreign keys",
    );
    let k = m.find_table(&ObjectName::new("other", "k")).unwrap();
    assert_eq!(k.foreign_keys.len(), 3);
}

#[test]
fn on_delete_set_null_with_a_column_list_is_raw_sql() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE TABLE p (t integer, id integer, PRIMARY KEY (t, id));
         CREATE TABLE c (t integer NOT NULL, pid integer,
                         CONSTRAINT c_p FOREIGN KEY (t, pid) REFERENCES p ON DELETE SET NULL (pid));",
        "set null cols",
    );
    assert!(
        m.objects
            .iter()
            .any(|o| o.create.contains("SET NULL (pid)")),
        "{:?}",
        m.objects
    );
}

#[test]
fn every_index_shape() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE EXTENSION IF NOT EXISTS pg_trgm;
         CREATE TABLE i (a integer, b text, c jsonb, d tsvector, e int4range, f point, g timestamptz);
         CREATE INDEX i_desc ON i (a DESC NULLS FIRST, b ASC NULLS FIRST, g DESC NULLS LAST);
         CREATE UNIQUE INDEX i_partial ON i (lower(b)) WHERE a > 0 AND b IS NOT NULL;
         CREATE INDEX i_incl ON i (a) INCLUDE (b, g);
         CREATE INDEX i_jsonb ON i USING gin (c jsonb_path_ops);
         CREATE INDEX i_trgm ON i USING gin (b public.gin_trgm_ops);
         CREATE INDEX i_gist ON i USING gist (e);
         CREATE INDEX i_spgist ON i USING spgist (f);
         CREATE INDEX i_brin ON i USING brin (g);
         CREATE INDEX i_hash ON i USING hash (b);
         CREATE INDEX i_coll ON i (b COLLATE \"C\");
         CREATE INDEX i_expr ON i ((a + 1), (b || 'x') text_pattern_ops DESC);
         CREATE INDEX \"i \"\"weird\"\" name\" ON i ((c ->> 'k'));
         CREATE UNIQUE INDEX i_nnd ON i (a, b) NULLS NOT DISTINCT;",
        "indexes",
    );
}

#[test]
fn checks_unique_and_raw_constraints() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE TABLE c (
           a integer, b integer, t text,
           CONSTRAINT c_a_check CHECK (a > 0),
           CONSTRAINT \"named \"\"x\"\"\" CHECK (a IS DISTINCT FROM b),
           CONSTRAINT c_t_check CHECK (t ~ '^[a-z]+$' AND length(t) < 10),
           CONSTRAINT c_ni CHECK (b <> 0) NO INHERIT,
           CONSTRAINT c_u UNIQUE (a, b) DEFERRABLE INITIALLY DEFERRED,
           CONSTRAINT c_ab_key UNIQUE (a),
           CONSTRAINT c_ux UNIQUE (t) INCLUDE (a),
           EXCLUDE USING btree (b WITH =)
         );
         ALTER TABLE c ADD CONSTRAINT c_nv CHECK (a < 100) NOT VALID;",
        "constraints",
    );
    let raw: Vec<&str> = m.objects.iter().map(|o| o.name.name.as_str()).collect();
    assert!(
        raw.contains(&"c.c_ni") && raw.contains(&"c.c_u") && raw.contains(&"c.c_nv"),
        "{raw:?}"
    );
}

#[test]
fn rls_forced_without_being_enabled_and_policies_with_roles() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_app') THEN CREATE ROLE dk_adv_app NOLOGIN; END IF;
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'Dk Adv Admin') THEN CREATE ROLE \"Dk Adv Admin\" NOLOGIN; END IF;
         END $$;
         CREATE TABLE f (id integer PRIMARY KEY, owner text);
         ALTER TABLE f FORCE ROW LEVEL SECURITY;
         CREATE TABLE r (id integer PRIMARY KEY, owner text);
         ALTER TABLE r ENABLE ROW LEVEL SECURITY;
         CREATE POLICY p_all ON r TO dk_adv_app, \"Dk Adv Admin\" USING (owner = current_user) WITH CHECK (owner = current_user);
         CREATE POLICY p_sub ON r FOR DELETE USING (EXISTS (SELECT 1 FROM f WHERE f.id = r.id));
         CREATE POLICY \"p cur\" ON r FOR UPDATE TO CURRENT_USER USING (true);",
        "rls",
    );
}

#[test]
fn triggers_in_every_state() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TABLE t (id integer PRIMARY KEY, v text);
         CREATE VIEW tv AS SELECT * FROM t;
         CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE FUNCTION trg_stmt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE TRIGGER a_on BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg();
         CREATE TRIGGER b_off BEFORE UPDATE OF v ON t FOR EACH ROW WHEN (OLD.v IS DISTINCT FROM NEW.v) EXECUTE FUNCTION trg();
         ALTER TABLE t DISABLE TRIGGER b_off;
         CREATE TRIGGER c_replica AFTER DELETE ON t FOR EACH ROW EXECUTE FUNCTION trg();
         ALTER TABLE t ENABLE REPLICA TRIGGER c_replica;
         CREATE TRIGGER d_always AFTER INSERT ON t REFERENCING NEW TABLE AS fresh FOR EACH STATEMENT EXECUTE FUNCTION trg_stmt();
         ALTER TABLE t ENABLE ALWAYS TRIGGER d_always;
         CREATE CONSTRAINT TRIGGER e_constraint AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION trg();
         CREATE TRIGGER f_instead INSTEAD OF INSERT ON tv FOR EACH ROW EXECUTE FUNCTION trg();",
        "triggers",
    );
}

#[test]
fn views_on_views_with_options_and_recursion() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE SCHEMA v;
         CREATE TABLE t (id integer PRIMARY KEY, parent integer, name text);
         CREATE VIEW z_base AS SELECT id, parent, name FROM t WHERE id > 0;
         CREATE VIEW v.a_mid WITH (check_option = local) AS SELECT id, name FROM z_base WHERE name IS NOT NULL;
         CREATE VIEW \"m top\" WITH (security_barrier, security_invoker = true) AS SELECT count(*) AS n FROM v.a_mid;
         CREATE RECURSIVE VIEW tree (id, depth) AS SELECT id, 0 FROM t WHERE parent IS NULL
           UNION ALL SELECT t.id, tree.depth + 1 FROM t JOIN tree ON t.parent = tree.id;",
        "views",
    );
}

#[test]
fn functions_procedures_overloads_and_dollar_quotes() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE SCHEMA f;
         CREATE TABLE orders (id integer PRIMARY KEY, total numeric);
         CREATE FUNCTION f.o(a integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT a';
         CREATE FUNCTION f.o(a text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT a';
         CREATE FUNCTION f.o(a integer, b integer DEFAULT 2, VARIADIC c text[] DEFAULT '{}') RETURNS integer LANGUAGE sql AS 'SELECT a + b';
         CREATE FUNCTION dollars() RETURNS text LANGUAGE plpgsql AS $x$ BEGIN RETURN $$ $y$ ' \" \"# $$; END $x$;
         CREATE FUNCTION secure() RETURNS void LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public
           AS $$ BEGIN PERFORM 1; END $$;
         CREATE PROCEDURE p(INOUT x integer) LANGUAGE plpgsql AS $$ BEGIN x := x + 1; END $$;
         CREATE FUNCTION atomic_total() RETURNS numeric LANGUAGE sql BEGIN ATOMIC SELECT sum(total) FROM public.orders; END;
         CREATE FUNCTION all_orders() RETURNS SETOF orders LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT * FROM orders; END $$;",
        "functions",
    );
    let overloads = m
        .objects
        .iter()
        .filter(|o| o.name.schema == "f" && o.name.name.starts_with("o("))
        .count();
    assert_eq!(overloads, 3);
}

#[test]
fn an_overload_with_a_long_signature_still_pulls() {
    let Some(server) = server() else { return };
    // `docs/pull.md`: overloads are named `name(args)`, and raw names are clipped to 63 bytes, so a real signature
    // must not make the model invalid.
    round_trip_sql(
        &server,
        "CREATE FUNCTION report(organization_id uuid, period_start timestamp with time zone, period_end timestamp with time zone)
           RETURNS integer LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION report(organization_id uuid, period_start timestamp with time zone, period_end timestamp with time zone, x integer)
           RETURNS integer LANGUAGE sql AS 'SELECT 2';",
        "long overloads",
    );
}

#[test]
fn objects_that_depend_on_user_functions_are_created_after_them() {
    let Some(server) = server() else { return };
    // A real-world database calls its own functions from defaults, checks, generated columns and index expressions.
    round_trip_sql(
        &server,
        "CREATE FUNCTION next_code() RETURNS text LANGUAGE sql AS $$ SELECT 'C-' || floor(random() * 1000)::text $$;
         CREATE FUNCTION is_nif(t text) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT t ~ '^[0-9]{8}[A-Z]$' $$;
         CREATE TABLE party (
           code text NOT NULL DEFAULT next_code(),
           nif text CHECK (is_nif(nif)),
           ok boolean GENERATED ALWAYS AS (is_nif(nif)) STORED
         );
         CREATE INDEX party_nif ON party (is_nif(nif));",
        "user functions in tables",
    );
}

#[test]
fn a_domain_whose_check_calls_a_user_function() {
    let Some(server) = server() else { return };
    // the dependency is in pg_depend (through the domain's constraint), like a view's
    round_trip_sql(
        &server,
        "CREATE FUNCTION z_is_nif(t text) RETURNS boolean LANGUAGE sql IMMUTABLE AS $$ SELECT t ~ '^[0-9]{8}[A-Z]$' $$;
         CREATE DOMAIN a_nif AS text CHECK (z_is_nif(VALUE));
         CREATE TABLE people (id integer PRIMARY KEY, nif a_nif);",
        "domain check function",
    );
}

#[test]
fn raw_objects_that_depend_on_user_functions_and_extensions_are_ordered() {
    let Some(server) = server() else { return };
    // a policy calling a function, a function over a table's row type, an exclusion constraint that needs an
    // extension's operator class
    round_trip_sql(
        &server,
        "CREATE EXTENSION IF NOT EXISTS btree_gist;
         CREATE FUNCTION z_admin() RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT current_setting('app.admin', true) = 'on' $$;
         CREATE TABLE people (id integer PRIMARY KEY, nif text, room integer, during tstzrange,
                              EXCLUDE USING gist (room WITH =, during WITH &&));
         ALTER TABLE people ENABLE ROW LEVEL SECURITY;
         CREATE POLICY a_admins ON people USING (z_admin());
         CREATE FUNCTION a_label(p people) RETURNS text LANGUAGE sql AS $$ SELECT p.nif $$;",
        "raw ordering",
    );
}

#[test]
fn a_table_row_type_used_as_a_column_type() {
    let Some(server) = server() else { return };
    if let Some(f) = refused_or_kept(
        &server,
        "CREATE TABLE z_inner (a integer, b text);
         CREATE TABLE a_outer (id integer PRIMARY KEY, payload z_inner, many z_inner[]);",
        "row type column",
    ) {
        panic!("{f}");
    }
}

#[test]
fn extensions_and_their_members_are_left_out_of_the_model() {
    let Some(server) = server() else { return };
    let m = round_trip_sql(
        &server,
        "CREATE SCHEMA ext;
         CREATE EXTENSION IF NOT EXISTS citext WITH SCHEMA ext;
         CREATE EXTENSION IF NOT EXISTS pgcrypto;
         CREATE EXTENSION IF NOT EXISTS hstore;
         CREATE TABLE e (id uuid PRIMARY KEY DEFAULT gen_random_uuid(), email ext.citext NOT NULL UNIQUE,
                         tags hstore, emails ext.citext[]);",
        "extensions",
    );
    // pgcrypto's and hstore's functions and citext's operators are not raw objects
    for o in &m.objects {
        assert!(
            matches!(o.kind, SqlObjectKind::Extension),
            "an extension member was pulled: {} {:?}",
            o.name,
            o.kind
        );
    }
    assert_eq!(m.objects.len(), 3);
    assert_eq!(m.schemas, ["ext"]);
}

#[test]
fn domains_over_domains_enums_and_with_checks() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TYPE st AS ENUM ('a', 'b');
         CREATE DOMAIN z_base AS numeric(10,2) DEFAULT 0 CHECK (VALUE >= 0);
         CREATE DOMAIN a_pos AS z_base NOT NULL CONSTRAINT \"Small\" CHECK (VALUE < 1000);
         CREATE DOMAIN st_d AS st DEFAULT 'a';
         CREATE TABLE d (x a_pos, y st_d, z z_base[]);",
        "domains",
    );
}

#[test]
fn a_domain_with_its_own_collation_is_not_dropped_silently() {
    let Some(server) = server() else { return };
    if let Some(f) = refused_or_kept(
        &server,
        "CREATE DOMAIN code AS text COLLATE \"C\";
         CREATE TABLE d (c code);",
        "domain collation",
    ) {
        panic!("{f}");
    }
}

#[test]
fn table_grants_differing_from_the_owner_default() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_reader') THEN CREATE ROLE dk_adv_reader NOLOGIN; END IF;
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'Dk \"Adv\" Writer') THEN CREATE ROLE \"Dk \"\"Adv\"\" Writer\" NOLOGIN; END IF;
         END $$;
         CREATE TABLE g (id integer PRIMARY KEY);
         GRANT SELECT ON g TO PUBLIC;
         GRANT SELECT, INSERT ON g TO dk_adv_reader WITH GRANT OPTION;
         GRANT ALL ON g TO \"Dk \"\"Adv\"\" Writer\";
         CREATE TABLE r (id integer);
         REVOKE TRUNCATE, DELETE ON r FROM postgres;",
        "grants",
    );
}

#[test]
fn grants_render_to_the_same_catalog_dump() {
    let Some(server) = server() else { return };
    // docs "Round trip" (3): rendering the model gives the same `catalog::dump`; the dump prints the ACL as stored
    let mut source = server.db_with(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_reader') THEN CREATE ROLE dk_adv_reader NOLOGIN; END IF;
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'Dk_Adv_Upper') THEN CREATE ROLE \"Dk_Adv_Upper\" NOLOGIN; END IF;
         END $$;
         CREATE TABLE g (id integer PRIMARY KEY);
         GRANT SELECT ON g TO dk_adv_reader;
         GRANT SELECT ON g TO \"Dk_Adv_Upper\";",
    );
    let m = pull::introspect(&mut source.client, &Options::default()).unwrap();
    let mut fresh = server.db();
    apply(
        &mut fresh.client,
        &generate::plan(None, &m, None).unwrap().unwrap().sql,
    )
    .unwrap();
    assert_eq!(dump(&mut fresh.client), dump(&mut source.client));
}

#[test]
fn storage_options_and_replica_identity() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TABLE s (id integer PRIMARY KEY, v text) WITH (fillfactor = 70, toast.autovacuum_enabled = false);
         ALTER TABLE s REPLICA IDENTITY FULL;
         CREATE TABLE n (id integer);
         ALTER TABLE n REPLICA IDENTITY NOTHING;",
        "storage",
    );
}

#[test]
fn a_key_index_with_storage_options_is_not_dropped_silently() {
    let Some(server) = server() else { return };
    // docs: an index with a storage option becomes raw SQL; the index behind a key is an index too
    if let Some(f) = refused_or_kept(
        &server,
        "CREATE TABLE k (id integer, c text,
                         CONSTRAINT k_pk PRIMARY KEY (id) WITH (fillfactor = 60),
                         CONSTRAINT k_c UNIQUE (c) WITH (fillfactor = 50));",
        "key fillfactor",
    ) {
        panic!("{f}");
    }
}

#[test]
fn dropped_columns_are_skipped() {
    let Some(server) = server() else { return };
    round_trip_sql(
        &server,
        "CREATE TABLE gaps (a integer, b text, c integer, d text);
         ALTER TABLE gaps DROP COLUMN b, DROP COLUMN c;
         CREATE SCHEMA lonely; CREATE SCHEMA \"Public\";",
        "gaps",
    );
}

#[test]
fn what_generate_would_refuse_is_invalid_and_writes_nothing() {
    let Some(server) = server() else { return };
    // docs: `pull` validates before writing; a database `generate` would refuse is `PullError::Invalid`
    for sql in [
        "CREATE TYPE nothing AS ENUM ();",
        "CREATE TABLE nothing ();",
        "CREATE TABLE was (x integer); ALTER TABLE was DROP COLUMN x;",
    ] {
        let mut db = server.db_with(sql);
        let dir = TempDir(tmp());
        let r = pull::pull(
            &mut db.client,
            dir.0.join("s.rs"),
            dir.0.join("m"),
            &Options::default(),
        );
        assert!(
            matches!(r, Err(PullError::Invalid(ref e)) if !e.is_empty()),
            "{sql}: {r:?}"
        );
        assert!(!dir.0.exists(), "{sql}: pull wrote files");
    }
}

#[test]
fn raw_names_that_collide_or_are_long_stay_distinct_and_short() {
    let Some(server) = server() else { return };
    let long = "t".repeat(63);
    let uni = "é".repeat(31); // 62 bytes
    let (i1, i2) = ("i".repeat(63), format!("{}j", "i".repeat(62)));
    let m = round_trip_sql(
        &server,
        &format!(
            "CREATE TABLE \"{long}\" (id integer, v integer) WITH (fillfactor = 80);
             CREATE INDEX \"{i1}\" ON \"{long}\" (v) WITH (fillfactor = 70);
             CREATE INDEX \"{i2}\" ON \"{long}\" (id) WITH (fillfactor = 71);
             CREATE INDEX options ON \"{long}\" (v, id) WITH (fillfactor = 72);
             CREATE TABLE \"{uni}\" (id integer, v integer);
             CREATE INDEX \"{uni}x\" ON \"{uni}\" (v) WITH (fillfactor = 70);
             CREATE INDEX \"{uni}y\" ON \"{uni}\" (id) WITH (fillfactor = 70);
             CREATE FUNCTION guard() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
             CREATE TABLE p (id integer);
             ALTER TABLE p ENABLE ROW LEVEL SECURITY;
             CREATE POLICY guard ON p USING (true);
             CREATE TRIGGER guard BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION guard();
             CREATE TABLE \"p.guard\" (id integer);"
        ),
        "raw names",
    );
    let names: BTreeSet<&ObjectName> = m.objects.iter().map(|o| &o.name).collect();
    assert_eq!(names.len(), m.objects.len());
    assert!(m.objects.iter().all(|o| o.name.name.len() <= 63));
}

// ---- what the model cannot hold: Unsupported, naming the object -----------------------------------------------------

#[test]
fn every_documented_unsupported_case_is_an_error_naming_the_object() {
    let Some(server) = server() else { return };
    let cases: &[(&str, &str)] = &[
        (
            "CREATE TABLE ev (at date) PARTITION BY RANGE (at); CREATE TABLE ev_2024 PARTITION OF ev FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');",
            "ev",
        ),
        (
            "CREATE TABLE base (a integer); CREATE TABLE child (b integer) INHERITS (base);",
            "child",
        ),
        ("CREATE UNLOGGED TABLE cache (k text PRIMARY KEY);", "cache"),
        (
            "CREATE TABLE t (a integer); CREATE MATERIALIZED VIEW mv AS SELECT a FROM t;",
            "mv",
        ),
        (
            "CREATE EXTENSION IF NOT EXISTS file_fdw; CREATE SERVER files FOREIGN DATA WRAPPER file_fdw; CREATE FOREIGN TABLE ft (a text) SERVER files OPTIONS (filename '/dev/null');",
            "ft",
        ),
        ("CREATE TYPE pair AS (a integer, b text);", "pair"),
        ("CREATE TYPE span AS RANGE (subtype = integer);", "span"),
        (
            "CREATE AGGREGATE total(integer) (sfunc = int4pl, stype = integer);",
            "total",
        ),
        (
            "CREATE TABLE t (a integer); CREATE RULE nothing AS ON INSERT TO t DO INSTEAD NOTHING;",
            "nothing",
        ),
        (
            "CREATE FUNCTION evt() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN END $$; CREATE EVENT TRIGGER ddl_watch ON ddl_command_start EXECUTE FUNCTION evt();",
            "ddl_watch",
        ),
        ("CREATE TABLE c (t text COLLATE \"C\");", "c"),
        (
            "CREATE TABLE i (id integer GENERATED ALWAYS AS IDENTITY (START WITH 100));",
            "id",
        ),
        (
            "CREATE TABLE i (id bigint GENERATED BY DEFAULT AS IDENTITY (CACHE 20));",
            "id",
        ),
        (
            "CREATE TABLE d (id integer, CONSTRAINT d_pk PRIMARY KEY (id) DEFERRABLE);",
            "d_pk",
        ),
        (
            "CREATE TABLE inc (id integer, v text, CONSTRAINT inc_pk PRIMARY KEY (id) INCLUDE (v));",
            "inc_pk",
        ),
        (
            "CREATE TABLE r (id integer NOT NULL); CREATE UNIQUE INDEX r_id ON r (id); ALTER TABLE r REPLICA IDENTITY USING INDEX r_id;",
            "r",
        ),
        ("CREATE TYPE text AS ENUM ('a');", "text"),
        ("CREATE TYPE int AS ENUM ('a');", "int"),
    ];
    for (sql, needle) in cases {
        expect_unsupported(&server, sql, needle);
    }
}

#[test]
fn privileges_granted_by_a_role_that_is_not_the_owner_are_unsupported() {
    let Some(server) = server() else { return };
    expect_unsupported(
        &server,
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_mid') THEN CREATE ROLE dk_adv_mid NOLOGIN; END IF;
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_end') THEN CREATE ROLE dk_adv_end NOLOGIN; END IF;
         END $$;
         CREATE TABLE g (id integer);
         GRANT SELECT ON g TO dk_adv_mid WITH GRANT OPTION;
         SET ROLE dk_adv_mid; GRANT SELECT ON g TO dk_adv_end; RESET ROLE;",
        "g",
    );
}

#[test]
fn objects_no_list_mentions_are_never_dropped_silently() {
    let Some(server) = server() else { return };
    // Not in "read", "raw", "Unsupported" nor "Not read": `docs/pull.md` promises nothing is dropped silently.
    let cases: &[(&str, &str)] = &[
        (
            "CREATE TABLE s (a integer, b integer); CREATE STATISTICS s_ab (dependencies) ON a, b FROM s;",
            "statistics",
        ),
        (
            "CREATE COLLATION nocase (provider = icu, locale = 'und-u-ks-level2', deterministic = false);",
            "collation",
        ),
        (
            "CREATE FUNCTION addt(text, text) RETURNS text LANGUAGE sql AS 'SELECT $1 || $2'; CREATE OPERATOR <^^> (leftarg = text, rightarg = text, function = addt);",
            "operator",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION es_simple (COPY = simple);",
            "text search configuration",
        ),
        (
            "CREATE TYPE st AS ENUM ('a'); CREATE FUNCTION st_int(st) RETURNS integer LANGUAGE sql AS 'SELECT 1'; CREATE CAST (st AS integer) WITH FUNCTION st_int(st);",
            "cast",
        ),
        (
            "CREATE TABLE t (a integer); CREATE VIEW v AS SELECT a FROM t; DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_adv_reader') THEN CREATE ROLE dk_adv_reader NOLOGIN; END IF; END $$; GRANT SELECT ON v TO dk_adv_reader;",
            "view grant",
        ),
        ("CREATE TYPE later;", "shell type"),
    ];
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|(sql, what)| refused_or_kept(&server, sql, what))
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} dropped silently:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

// ---- the schemas option ---------------------------------------------------------------------------------------------

#[test]
fn unknown_and_excluded_schemas_are_unknown_schema() {
    let Some(server) = server() else { return };
    let mut db = server.db_with("CREATE SCHEMA app; CREATE EXTENSION IF NOT EXISTS citext;");
    // `diesel_kit` exists once something was migrated
    let dir = TempDir(tmp());
    std::fs::create_dir_all(dir.0.join("0000_x")).unwrap();
    std::fs::write(dir.0.join("0000_x/migration.sql"), "SELECT 1;").unwrap();
    migrate::migrate(&mut db.client, &dir.0, &opts()).unwrap();
    for bad in [
        "nope",
        "diesel_kit",
        "pg_catalog",
        "information_schema",
        "pg_toast",
        "APP",
        "app ",
        "",
    ] {
        match pull::introspect(&mut db.client, &Options::default().schemas([bad])) {
            Err(PullError::UnknownSchema(s)) => assert_eq!(s, bad),
            other => panic!("schema {bad:?}: {other:?}"),
        }
    }
    // the default never reads diesel_kit
    let m = pull::introspect(&mut db.client, &Options::default()).unwrap();
    assert_eq!(m.schemas, ["app"]);
    assert!(m.tables.is_empty(), "{:?}", m.tables);
    // public and a listed schema; duplicates are harmless
    let m = pull::introspect(
        &mut db.client,
        &Options::default().schemas(["app", "public", "app"]),
    )
    .unwrap();
    assert_eq!(m.schemas, ["app"]);
}

#[test]
fn a_subset_crossing_into_an_unpulled_schema_is_an_error() {
    let Some(server) = server() else { return };
    let mut db = server.db_with(
        "CREATE SCHEMA a; CREATE SCHEMA b;
         CREATE TYPE a.kind AS ENUM ('x');
         CREATE TABLE a.parent (id integer PRIMARY KEY);
         CREATE TABLE b.child (id integer REFERENCES a.parent);
         CREATE TABLE b.typed (k a.kind[]);",
    );
    match pull::introspect(&mut db.client, &Options::default().schemas(["b"])) {
        Err(PullError::Unsupported { object, .. }) => assert!(object.contains("b."), "{object}"),
        other => panic!("{other:?}"),
    }
    // pulling only the target side is fine and self-contained
    let m = pull::introspect(&mut db.client, &Options::default().schemas(["a"])).unwrap();
    assert_eq!(m.tables.len(), 1);
    assert_eq!(m.enums.len(), 1);
    // and a subset only reads its own schemas
    let only_public =
        pull::introspect(&mut db.client, &Options::default().schemas(["public"])).unwrap();
    assert!(only_public.tables.is_empty() && only_public.schemas.is_empty());
}

#[test]
#[ignore = "contract doubt: docs list only enums and FK targets as cross-schema errors; a domain (or function) from an unpulled schema yields a baseline that fails on a fresh database"]
fn a_subset_pull_gives_a_baseline_that_applies_on_a_fresh_database() {
    let Some(server) = server() else { return };
    // the pulled schema `app` is self-contained except for what it uses from `lib`, which is not pulled
    let mut db = server.db_with(
        "CREATE SCHEMA lib; CREATE SCHEMA app;
         CREATE DOMAIN lib.money AS numeric(12,2);
         CREATE TABLE app.t (id integer PRIMARY KEY, amount lib.money);",
    );
    let r = pull::introspect(&mut db.client, &Options::default().schemas(["app"]));
    match r {
        Err(PullError::Unsupported { .. }) => {}
        Ok(m) => {
            let sql = generate::plan(None, &m, None).unwrap().unwrap().sql;
            let mut fresh = server.db();
            // contract: either refused, or the baseline creates the schema on a fresh database
            apply(&mut fresh.client, &sql)
                .unwrap_or_else(|e| panic!("subset baseline does not apply: {e}\n{sql}"));
        }
        Err(e) => panic!("{e:?}"),
    }
}

// ---- read-only, session, concurrency --------------------------------------------------------------------------------

#[test]
fn pull_works_on_a_read_only_database_and_leaves_the_session_as_it_was() {
    let Some(server) = server() else { return };
    let mut db = server.db_with(REALWORLD_SQL);
    let expected = pull::introspect(&mut db.client, &Options::default()).unwrap();
    db.admin
        .batch_execute(&format!(
            "ALTER DATABASE \"{}\" SET default_transaction_read_only = on",
            db.name
        ))
        .unwrap();
    let mut ro = server.connect(&db);
    ro.batch_execute("SET search_path = \"Odd Schema\", billing; SET statement_timeout = '7s'")
        .unwrap();
    let before = full(&mut ro);
    let m = pull::introspect(&mut ro, &Options::default()).unwrap();
    assert_eq!(
        m, expected,
        "the session's search_path changed what was read"
    );
    let dir = TempDir(tmp());
    pull::pull(
        &mut ro,
        dir.0.join("schema.rs"),
        dir.0.join("migrations"),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(full(&mut ro), before);
    let path: String = ro.query_one("SHOW search_path", &[]).unwrap().get(0);
    assert_eq!(path, "\"Odd Schema\", billing");
    let timeout: String = ro.query_one("SHOW statement_timeout", &[]).unwrap().get(0);
    assert_eq!(timeout, "7s");
    // the session is usable and not left inside a transaction
    let in_tx: i64 = ro.query_one("SELECT count(*) FROM pg_stat_activity WHERE pid = pg_backend_pid() AND state LIKE 'idle in%'", &[]).unwrap().get(0);
    assert_eq!(in_tx, 0);
    db.admin
        .batch_execute(&format!(
            "ALTER DATABASE \"{}\" RESET default_transaction_read_only",
            db.name
        ))
        .unwrap();
}

#[test]
fn pull_under_concurrent_ddl_sees_one_consistent_state() {
    let Some(server) = server() else { return };
    let mut db = server.db_with("CREATE TABLE base (id integer PRIMARY KEY);");
    // docs: one REPEATABLE READ, read-only transaction, so the read is one consistent snapshot
    let mut writer = server.connect(&db);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut i = 0u32;
        while !flag.load(Ordering::SeqCst) {
            // each step creates or drops a whole group atomically: a table, its enum, its index, its FK and its view
            let sql = if i.is_multiple_of(2) {
                "BEGIN; CREATE TYPE k AS ENUM ('a'); CREATE TABLE side (id integer PRIMARY KEY, b integer REFERENCES base, k k, c text);
                 CREATE INDEX side_c ON side (lower(c)); CREATE VIEW side_v AS SELECT id FROM side; COMMIT;"
            } else {
                "BEGIN; DROP VIEW side_v; DROP TABLE side; DROP TYPE k; COMMIT;"
            };
            writer.batch_execute(sql).unwrap();
            i += 1;
        }
        i
    });
    let deadline = Instant::now() + Duration::from_secs(6);
    let (mut with, mut without, mut errors, mut panics) = (0, 0, Vec::new(), Vec::new());
    while Instant::now() < deadline {
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pull::introspect(&mut db.client, &Options::default())
        }));
        match read {
            Err(p) => {
                panics.push(panic_text(&p));
                // the client may be mid-transaction after a panic
                db.client = server.connect(&db);
            }
            Ok(Ok(m)) => {
                m.validate()
                    .unwrap_or_else(|e| panic!("a half state was read: {e:?}\n{m:?}"));
                let side = m.tables.iter().any(|t| t.name.name == "side");
                let view = m.objects.iter().any(|o| o.name.name == "side_v");
                let k = !m.enums.is_empty();
                assert!(
                    side == view && side == k,
                    "half a group was read: table {side}, view {view}, enum {k}"
                );
                if side {
                    let t = m.tables.iter().find(|t| t.name.name == "side").unwrap();
                    assert_eq!(
                        (t.columns.len(), t.foreign_keys.len(), t.indexes.len()),
                        (4, 1, 1)
                    );
                    with += 1;
                } else {
                    without += 1;
                }
            }
            Ok(Err(PullError::Db(e))) => errors.push(e),
            Ok(Err(e)) => panic!("{e:?}"),
        }
    }
    stop.store(true, Ordering::SeqCst);
    let steps = handle.join().unwrap();
    eprintln!(
        "concurrent ddl: {steps} steps, {with} reads with, {without} without, {} db errors {:?}, {} panics {:?}",
        errors.len(),
        errors.first(),
        panics.len(),
        panics.first()
    );
    // the library never panics on what the database returns
    assert!(
        panics.is_empty(),
        "{} reads panicked: {:?}",
        panics.len(),
        panics.first()
    );
    // a database error is not a wrong model, but a pull should not fail just because someone else runs DDL
    assert!(
        errors.is_empty(),
        "{} of {} reads failed: {:?}",
        errors.len(),
        with + without + errors.len(),
        errors.first()
    );
}

// ---- the file layer -----------------------------------------------------------------------------------------------------

#[test]
fn pull_writes_three_files_deterministically_into_paths_with_spaces() {
    let Some(server) = server() else { return };
    let mut db = server.db_with(HOSTILE_SQL);
    let one = TempDir(tmp());
    let two = TempDir(tmp());
    let write = |db: &mut Db, root: &Path| {
        pull::pull(
            &mut db.client,
            root.join("src dir/schema def.rs"),
            root.join("mi grations"),
            &Options::default(),
        )
        .unwrap()
    };
    let a = write(&mut db, &one.0);
    let b = write(&mut db, &two.0);
    assert_eq!(a.model, b.model);
    assert_eq!(a.baseline, one.0.join("mi grations").join(BASELINE_FOLDER));
    let files = |root: &Path| -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for rel in [
            "src dir/schema def.rs",
            "mi grations/0000_pull/migration.sql",
            "mi grations/0000_pull/snapshot.json",
        ] {
            out.push((rel.to_owned(), std::fs::read(root.join(rel)).unwrap()));
        }
        // nothing else
        let entries: Vec<_> = std::fs::read_dir(root.join("mi grations/0000_pull"))
            .unwrap()
            .collect();
        assert_eq!(entries.len(), 2);
        let entries: Vec<_> = std::fs::read_dir(root.join("mi grations"))
            .unwrap()
            .collect();
        assert_eq!(entries.len(), 1);
        out
    };
    let (fa, fb) = (files(&one.0), files(&two.0));
    for ((name, x), (_, y)) in fa.iter().zip(&fb) {
        assert!(
            x == y,
            "{name} differs between two pulls of the same database"
        );
    }
    let sql = String::from_utf8(fa[1].1.clone()).unwrap();
    assert!(sql.starts_with(BASELINE_HEADER));
    assert_eq!(
        String::from_utf8(fa[0].1.clone()).unwrap(),
        pull::to_rust(&a.model)
    );
    // the snapshot on disk is the model
    let snap = Snapshot::read(a.baseline.join("snapshot.json")).unwrap();
    assert!(
        generate::plan(Some(&snap), &a.model, None)
            .unwrap()
            .is_none()
    );
    // the baseline is exactly what generate writes for the model from empty
    let planned = generate::plan(None, &a.model, None).unwrap().unwrap();
    assert_eq!(sql, format!("{BASELINE_HEADER}{}", planned.sql));
}

#[test]
fn pull_refuses_any_existing_entry_and_writes_nothing() {
    let Some(server) = server() else { return };
    let mut db = server.db_with("CREATE TABLE t (id integer PRIMARY KEY);");
    let root = TempDir(tmp());
    let migrations = root.0.join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    // a hidden file is an entry
    std::fs::write(migrations.join(".gitkeep"), "").unwrap();
    let schema = root.0.join("src/schema_def.rs");
    assert!(matches!(
        pull::pull(&mut db.client, &schema, &migrations, &Options::default()),
        Err(PullError::HasHistory(p)) if p == migrations
    ));
    assert!(!schema.exists() && !root.0.join("src").exists());
    // an empty folder is fine
    std::fs::remove_file(migrations.join(".gitkeep")).unwrap();
    // the schema file existing, even empty, refuses before reading anything
    std::fs::create_dir_all(schema.parent().unwrap()).unwrap();
    std::fs::write(&schema, "").unwrap();
    assert!(matches!(
        pull::pull(&mut db.client, &schema, &migrations, &Options::default()),
        Err(PullError::SchemaFileExists(p)) if p == schema
    ));
    assert_eq!(std::fs::read_to_string(&schema).unwrap(), "");
    assert_eq!(std::fs::read_dir(&migrations).unwrap().count(), 0);
    // the schema file being a directory is "exists" too
    std::fs::remove_file(&schema).unwrap();
    std::fs::create_dir_all(&schema).unwrap();
    assert!(matches!(
        pull::pull(&mut db.client, &schema, &migrations, &Options::default()),
        Err(PullError::SchemaFileExists(_))
    ));
    std::fs::remove_dir(&schema).unwrap();
    // the migrations "folder" being a file is an error, not a panic, and nothing is written
    let as_file = root.0.join("migrations.txt");
    std::fs::write(&as_file, "x").unwrap();
    let r = pull::pull(&mut db.client, &schema, &as_file, &Options::default());
    assert!(
        matches!(r, Err(PullError::Io(_) | PullError::HasHistory(_))),
        "{r:?}"
    );
    assert!(!schema.exists());
    // an invalid / unsupported database writes nothing either
    db.client
        .batch_execute("CREATE UNLOGGED TABLE u (a integer)")
        .unwrap();
    let r = pull::pull(&mut db.client, &schema, &migrations, &Options::default());
    assert!(matches!(r, Err(PullError::Unsupported { .. })), "{r:?}");
    assert!(!schema.exists());
    assert_eq!(std::fs::read_dir(&migrations).unwrap().count(), 0);
}

#[test]
fn a_pulled_empty_database_is_a_valid_project() {
    let Some(server) = server() else { return };
    let mut db = server.db();
    let root = TempDir(tmp());
    let migrations = root.0.join("migrations");
    let p = pull::pull(
        &mut db.client,
        root.0.join("schema.rs"),
        &migrations,
        &Options::default(),
    )
    .unwrap();
    assert_eq!(p.model, Model::new());
    assert_eq!(
        std::fs::read_to_string(p.baseline.join("migration.sql")).unwrap(),
        BASELINE_HEADER
    );
    assert!(
        generate::generate(&migrations, "next", &p.model, None)
            .unwrap()
            .is_none()
    );
    let mut fresh = server.db();
    let r = migrate::migrate(&mut fresh.client, &migrations, &opts()).unwrap();
    assert_eq!(r.applied.len(), 1);
    migrate::mark_applied(&mut db.client, &migrations, BASELINE_FOLDER).unwrap();
    let report = diesel_kit::check::check(
        &server.config,
        &migrations,
        &p.model,
        None,
        &diesel_kit::check::Options::default(),
    )
    .unwrap();
    assert!(report.is_ok(), "{:?}", report.failures);
}

#[test]
fn the_hostile_baseline_migrates_checks_and_generates_nothing() {
    let Some(server) = server() else { return };
    let mut db = server.db_with(HOSTILE_SQL);
    let root = TempDir(tmp());
    let migrations = root.0.join("migrations");
    let p = pull::pull(
        &mut db.client,
        root.0.join("schema.rs"),
        &migrations,
        &Options::default(),
    )
    .unwrap();
    assert!(
        generate::generate(&migrations, "after", &p.model, None)
            .unwrap()
            .is_none()
    );
    let mut fresh = server.db();
    migrate::migrate(&mut fresh.client, &migrations, &opts()).unwrap();
    same_database(
        &full(&mut db.client),
        &full(&mut fresh.client),
        "hostile via migrate",
    );
    let report = diesel_kit::check::check(
        &server.config,
        &migrations,
        &p.model,
        None,
        &diesel_kit::check::Options::default(),
    )
    .unwrap();
    assert!(report.is_ok(), "{:?}", report.failures);
}

// ---- mark_applied -----------------------------------------------------------------------------------------------------

fn pulled_project(server: &Server, sql: &str) -> (Db, TempDir, PathBuf, Model) {
    let mut db = server.db_with(sql);
    let root = TempDir(tmp());
    let migrations = root.0.join("migrations");
    let p = pull::pull(
        &mut db.client,
        root.0.join("schema.rs"),
        &migrations,
        &Options::default(),
    )
    .unwrap();
    (db, root, migrations, p.model)
}

fn lock_is_free(client: &mut Client) -> bool {
    let free: bool = client
        .query_one("SELECT pg_try_advisory_lock($1)", &[&migrate::LOCK_KEY])
        .unwrap()
        .get(0);
    if free {
        client
            .execute("SELECT pg_advisory_unlock($1)", &[&migrate::LOCK_KEY])
            .unwrap();
    }
    free
}

#[test]
fn mark_applied_runs_no_sql_even_when_the_baseline_would_fail() {
    let Some(server) = server() else { return };
    let (mut db, _root, migrations, _) = pulled_project(&server, REALWORLD_SQL);
    // on the source the baseline would fail (everything exists): mark_applied must not try
    let before = full(&mut db.client);
    migrate::mark_applied(&mut db.client, &migrations, BASELINE_FOLDER).unwrap();
    assert_eq!(full(&mut db.client), before);
    let st = migrate::status(&mut db.client, &migrations).unwrap();
    assert_eq!(st.applied, [BASELINE_FOLDER]);
    assert!(st.pending.is_empty());
    // the recorded row: duration 0
    let rows = db
        .client
        .query("SELECT * FROM diesel_kit.migrations", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    // and on an empty database it also runs nothing (docs: it does not verify the database)
    let mut empty = server.db();
    migrate::mark_applied(&mut empty.client, &migrations, BASELINE_FOLDER).unwrap();
    assert!(
        dump(&mut empty.client)
            .iter()
            .all(|l| l == "schema public" || l == "extension plpgsql"),
        "{:?}",
        dump(&mut empty.client)
    );
}

#[test]
fn mark_applied_refusals_are_typed_and_leave_no_lock_and_no_row() {
    let Some(server) = server() else { return };
    let (mut db, _root, m, model) =
        pulled_project(&server, "CREATE TABLE t (id integer PRIMARY KEY);");
    let mut other = server.connect(&db);
    for name in [
        "",
        "0000",
        "0000_pull/",
        "../0000_pull",
        "0000_PULL",
        "0000_pull ",
        "0001_nope",
    ] {
        let r = migrate::mark_applied(&mut db.client, &m, name);
        assert!(
            matches!(r, Err(MigrateError::NotFound { .. })),
            "{name:?}: {r:?}"
        );
        assert!(lock_is_free(&mut other), "lock held after {name:?}");
    }
    // not a migrations folder at all
    let r = migrate::mark_applied(&mut db.client, m.join("nope"), BASELINE_FOLDER);
    assert!(r.is_err(), "{r:?}");
    assert!(lock_is_free(&mut other));
    // a later one cannot skip the baseline
    let mut next = model.clone();
    next.schemas.push("extra".to_owned());
    generate::generate(&m, "extra", &next, None)
        .unwrap()
        .unwrap();
    match migrate::mark_applied(&mut db.client, &m, "0001_extra") {
        Err(MigrateError::EarlierUnapplied { unapplied, .. }) => {
            assert_eq!(unapplied, [BASELINE_FOLDER]);
        }
        other => panic!("{other:?}"),
    }
    assert!(lock_is_free(&mut other));
    assert!(
        migrate::status(&mut db.client, &m)
            .unwrap()
            .applied
            .is_empty()
    );
    // record it, then twice is AlreadyApplied
    migrate::mark_applied(&mut db.client, &m, BASELINE_FOLDER).unwrap();
    assert!(matches!(
        migrate::mark_applied(&mut db.client, &m, BASELINE_FOLDER),
        Err(MigrateError::AlreadyApplied { .. })
    ));
    assert!(lock_is_free(&mut other));
    // an edited baseline is caught on the next run (mark_applied verifies the applied ones like migrate)
    let sql = m.join(BASELINE_FOLDER).join("migration.sql");
    let text = std::fs::read_to_string(&sql).unwrap();
    std::fs::write(&sql, format!("{text}\n-- edited\n")).unwrap();
    let r = migrate::mark_applied(&mut db.client, &m, "0001_extra");
    assert!(
        matches!(r, Err(MigrateError::Edited { ref name }) if name == BASELINE_FOLDER),
        "{r:?}"
    );
    assert!(lock_is_free(&mut other));
    assert!(matches!(
        migrate::migrate(&mut db.client, &m, &opts()),
        Err(MigrateError::Edited { .. })
    ));
    std::fs::write(&sql, text).unwrap();
    // then the next migration applies on top of the baseline
    let report = migrate::migrate(&mut db.client, &m, &opts()).unwrap();
    assert_eq!(
        report
            .applied
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["0001_extra"]
    );
    // the session settings survive mark_applied
    db.client.batch_execute("SET lock_timeout = '3s'").unwrap();
    let _ = migrate::mark_applied(&mut db.client, &m, BASELINE_FOLDER);
    let lt: String = db
        .client
        .query_one("SHOW lock_timeout", &[])
        .unwrap()
        .get(0);
    assert_eq!(lt, "3s");
}

#[test]
fn mark_applied_waits_for_the_lock_and_two_at_once_record_once() {
    let Some(server) = server() else { return };
    let (db, _root, m, _) = pulled_project(&server, "CREATE TABLE t (id integer PRIMARY KEY);");
    // another runner holds the lock: mark_applied waits, then records
    let mut holder = server.connect(&db);
    holder
        .execute("SELECT pg_advisory_lock($1)", &[&migrate::LOCK_KEY])
        .unwrap();
    let mut config = server.config.clone();
    let name = db.name.clone();
    let dir = m.clone();
    let started = Instant::now();
    let waiter = std::thread::spawn(move || {
        let mut c = config.dbname(&name).connect(NoTls).unwrap();
        let r = migrate::mark_applied(&mut c, &dir, BASELINE_FOLDER);
        (r, Instant::now())
    });
    std::thread::sleep(Duration::from_millis(600));
    let released = Instant::now();
    holder
        .execute("SELECT pg_advisory_unlock($1)", &[&migrate::LOCK_KEY])
        .unwrap();
    let (r, done) = waiter.join().unwrap();
    r.unwrap();
    assert!(
        done >= released,
        "mark_applied did not wait for the lock ({:?})",
        started.elapsed()
    );

    // two sessions at once on a fresh database: exactly one records it
    let fresh = server.db();
    let results: Vec<_> = (0..4)
        .map(|_| {
            let mut config = server.config.clone();
            let name = fresh.name.clone();
            let dir = m.clone();
            std::thread::spawn(move || {
                let mut c = config.dbname(&name).connect(NoTls).unwrap();
                migrate::mark_applied(&mut c, &dir, BASELINE_FOLDER)
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    let ok = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(ok, 1, "{results:?}");
    assert!(
        results
            .iter()
            .filter(|r| r.is_err())
            .all(|r| matches!(r, Err(MigrateError::AlreadyApplied { .. }))),
        "{results:?}"
    );
}

#[test]
fn mark_applied_and_migrate_at_once_never_apply_and_record_both() {
    let Some(server) = server() else { return };
    let (_src, _root, m, _) = pulled_project(&server, REALWORLD_SQL);
    for _ in 0..3 {
        let fresh = server.db();
        let (mut c1, mut c2) = (server.config.clone(), server.config.clone());
        let (n1, n2) = (fresh.name.clone(), fresh.name.clone());
        let (d1, d2) = (m.clone(), m.clone());
        let a = std::thread::spawn(move || {
            let mut c = c1.dbname(&n1).connect(NoTls).unwrap();
            migrate::migrate(&mut c, &d1, &migrate::Options::default()).map(|r| r.applied.len())
        });
        let b = std::thread::spawn(move || {
            let mut c = c2.dbname(&n2).connect(NoTls).unwrap();
            migrate::mark_applied(&mut c, &d2, BASELINE_FOLDER)
        });
        let (ra, rb) = (a.join().unwrap(), b.join().unwrap());
        // one of them wins; the other sees it done
        match (&ra, &rb) {
            (Ok(1), Err(MigrateError::AlreadyApplied { .. })) | (Ok(0), Ok(())) => {}
            other => panic!("{other:?}"),
        }
        let mut c = server.connect(&fresh);
        let rows: i64 = c
            .query_one("SELECT count(*) FROM diesel_kit.migrations", &[])
            .unwrap()
            .get(0);
        assert_eq!(rows, 1);
    }
}

// ---- hostile sizes ----------------------------------------------------------------------------------------------------

#[test]
fn huge_databases_pull_without_panics() {
    let Some(server) = server() else { return };
    let cols: Vec<String> = (0..1600).map(|i| format!("c{i} integer")).collect();
    let mut sql = format!("CREATE TABLE wide ({});\n", cols.join(", "));
    let labels: Vec<String> = (0..1000).map(|i| format!("'label {i} ''x'''")).collect();
    sql.push_str(&format!(
        "CREATE TYPE big AS ENUM ({});\n",
        labels.join(", ")
    ));
    for i in 0..300 {
        let fk = if i > 0 {
            format!(", p integer REFERENCES t{} (id)", i - 1)
        } else {
            String::new()
        };
        sql.push_str(&format!(
            "CREATE TABLE t{i} (id integer PRIMARY KEY, b big{fk});\n"
        ));
    }
    sql.push_str("CREATE VIEW v0 AS SELECT id FROM t0;\n");
    for i in 1..60 {
        sql.push_str(&format!("CREATE VIEW v{i} AS SELECT id FROM v{};\n", i - 1));
    }
    let started = Instant::now();
    let m = round_trip_sql(&server, &sql, "huge");
    eprintln!("huge round trip: {:?}", started.elapsed());
    assert_eq!(m.tables.len(), 301);
    assert_eq!(
        m.find_table(&ObjectName::public("wide"))
            .unwrap()
            .columns
            .len(),
        1600
    );
    assert_eq!(m.enums[0].values.len(), 1000);
    assert_eq!(m.objects.len(), 60);
    let rust = pull::to_rust(&m);
    assert!(rust.len() > 10_000);
}

// ---- seeded random round trips -----------------------------------------------------------------------------------------

#[test]
fn random_databases_round_trip() {
    let Some(server) = server() else { return };
    let seeds: u64 = std::env::var("DIESEL_KIT_PULL_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let mut failures = Vec::new();
    for seed in 0..seeds {
        let mut g = generate_support::Gen::new(0x5eed_0000 + seed);
        let model = g.model();
        let Some(m) = generate::plan(None, &model, None).unwrap() else {
            continue;
        };
        let mut db = server.db();
        if let Err(e) = apply(&mut db.client, &m.sql) {
            panic!(
                "seed {seed}: the generated model does not apply: {e}\n{}",
                m.sql
            );
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let pulled = round_trip(&server, &mut db, &format!("seed {seed}"));
            // what diesel-kit created comes back with the same tables, columns, enums and sequences
            let names = |m: &Model| -> BTreeSet<String> {
                m.tables
                    .iter()
                    .flat_map(|t| {
                        t.columns
                            .iter()
                            .map(move |c| format!("{}.{}", t.name, c.name))
                    })
                    .chain(
                        m.enums
                            .iter()
                            .map(|e| format!("enum {} {:?}", e.name, e.values)),
                    )
                    .chain(m.sequences.iter().map(|s| format!("seq {}", s.name)))
                    .chain(m.schemas.iter().map(|s| format!("schema {s}")))
                    .collect()
            };
            assert_eq!(names(&pulled), names(&model), "seed {seed}");
        }));
        if let Err(e) = r {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            failures.push(format!(
                "seed {seed}: {}",
                msg.chars().take(1500).collect::<String>()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {seeds} seeds failed:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
