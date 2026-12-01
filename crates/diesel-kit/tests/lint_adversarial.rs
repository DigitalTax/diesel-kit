//! Issue #6 attacked from the contract (`docs/lint.md`, `docs/generate.md`): acknowledgement placement, statement
//! splitting, each rule against its closest safe twin, "existing table" edges, `lint_migrations` on the file system,
//! `plan`/`generate` on real schema changes, seeded safe-only evolutions and hostile input.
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

use diesel_kit::Model;
use diesel_kit::generate::{self, AlwaysCreate};
use diesel_kit::lint::{LintError, RULES, Report, lint_migrations, lint_sql};
use diesel_kit::model::{
    Check, Column, ForeignKey, Index, IndexColumn, ObjectName, PrimaryKey, SqlType, Table, Unique,
};

// ---- helpers -----------------------------------------------------------------------------------------------------

fn report(sql: &str) -> Report {
    lint_sql(sql).unwrap_or_else(|e| panic!("{e}\n{sql:?}"))
}

/// Unacknowledged rule ids, in report order.
fn open(sql: &str) -> Vec<String> {
    report(sql)
        .unacknowledged
        .into_iter()
        .map(|f| f.rule)
        .collect()
}

/// Acknowledged rule ids, in report order.
fn acked(sql: &str) -> Vec<String> {
    report(sql)
        .acknowledged
        .into_iter()
        .map(|a| a.finding.rule)
        .collect()
}

#[track_caller]
fn fires(sql: &str, rule: &str) {
    assert_eq!(open(sql), [rule], "{sql:?}");
}

#[track_caller]
fn quiet(sql: &str) {
    assert_eq!(open(sql), Vec::<String>::new(), "{sql:?}");
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("diesel-kit-lint-adv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_migration(dir: &Path, folder: &str, sql: impl AsRef<[u8]>) {
    std::fs::create_dir_all(dir.join(folder)).unwrap();
    std::fs::write(dir.join(folder).join("migration.sql"), sql).unwrap();
}

fn folder_names(reports: &[diesel_kit::lint::MigrationReport]) -> Vec<String> {
    reports
        .iter()
        .map(|r| {
            r.file
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Runs an `#[ignore]` child test of this binary in its own process: a stack overflow aborts the process, so it can
/// only be observed from outside.
fn run_child(name: &str) -> std::process::Output {
    Command::new(std::env::current_exe().unwrap())
        .args([
            name,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap()
}

// ---- every rule: a true positive and its closest true negative ---------------------------------------------------

#[test]
fn rules_list_is_the_documented_one() {
    let mut ids = RULES.to_vec();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "adding-field-with-default",
            "adding-foreign-key-constraint",
            "adding-not-nullable-field",
            "adding-required-field",
            "ban-drop-column",
            "ban-drop-table",
            "changing-column-type",
            "constraint-missing-not-valid",
            "require-concurrent-index-creation",
            "unparsable-statement",
        ]
    );
}

#[test]
fn adding_required_field_and_its_twins() {
    fires(
        "ALTER TABLE \"public\".\"users\" ADD COLUMN \"age\" integer NOT NULL;",
        "adding-required-field",
    );
    fires(
        "alter table users add age int not null;",
        "adding-required-field",
    );
    quiet("ALTER TABLE users ADD COLUMN age integer NOT NULL DEFAULT 18;");
    quiet("ALTER TABLE users ADD COLUMN nick text NOT NULL DEFAULT '';");
    quiet("ALTER TABLE users ADD COLUMN age integer NULL;");
}

#[test]
fn not_null_with_default_null_is_still_without_a_default() {
    // contract: NOT NULL without a default; `DEFAULT NULL` is no default in PostgreSQL, the ALTER fails on any row
    fires(
        "ALTER TABLE users ADD COLUMN age integer NOT NULL DEFAULT NULL;",
        "adding-required-field",
    );
}

#[test]
fn adding_not_nullable_field_and_its_twin() {
    fires(
        "ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
        "adding-not-nullable-field",
    );
    quiet("ALTER TABLE users ALTER COLUMN email DROP NOT NULL;");
}

#[test]
fn drops_and_their_twins() {
    fires("ALTER TABLE users DROP COLUMN legacy;", "ban-drop-column");
    fires("ALTER TABLE users DROP legacy;", "ban-drop-column");
    fires(
        "ALTER TABLE IF EXISTS users DROP COLUMN IF EXISTS legacy;",
        "ban-drop-column",
    );
    quiet("ALTER TABLE users DROP CONSTRAINT users_ck;");
    fires("DROP TABLE users;", "ban-drop-table");
    fires(
        "DROP TABLE IF EXISTS \"public\".\"users\";",
        "ban-drop-table",
    );
    quiet("DROP INDEX users_email_idx;");
    quiet("DROP VIEW users_v;");
}

#[test]
fn dropping_two_tables_in_one_statement_is_flagged() {
    assert!(open("DROP TABLE a, b;").contains(&"ban-drop-table".to_owned()));
}

#[test]
fn changing_column_type_and_its_twin() {
    fires(
        "ALTER TABLE users ALTER COLUMN id TYPE bigint;",
        "changing-column-type",
    );
    fires(
        "ALTER TABLE users ALTER COLUMN n SET DATA TYPE text USING n::text;",
        "changing-column-type",
    );
    quiet("ALTER TABLE users ALTER COLUMN n SET DEFAULT 0;");
    quiet("ALTER TABLE users RENAME COLUMN n TO m;");
}

#[test]
fn adding_field_with_default_volatile_vs_stable() {
    fires(
        "ALTER TABLE users ADD COLUMN token uuid DEFAULT gen_random_uuid();",
        "adding-field-with-default",
    );
    fires(
        "ALTER TABLE users ADD COLUMN seen timestamptz DEFAULT clock_timestamp();",
        "adding-field-with-default",
    );
    // constants and `now()` (stable) do not rewrite the table
    quiet("ALTER TABLE users ADD COLUMN seen timestamptz DEFAULT now();");
    quiet("ALTER TABLE users ADD COLUMN active boolean DEFAULT true;");
}

#[test]
fn index_creation_and_its_twins() {
    fires(
        "CREATE INDEX i ON users (email);",
        "require-concurrent-index-creation",
    );
    fires(
        "CREATE UNIQUE INDEX i ON users (email);",
        "require-concurrent-index-creation",
    );
    fires(
        "CREATE INDEX IF NOT EXISTS i ON \"public\".\"users\" USING btree (email) WHERE email IS NOT NULL;",
        "require-concurrent-index-creation",
    );
    quiet("CREATE INDEX CONCURRENTLY i ON users (email);");
    quiet("CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON users (email);");
}

#[test]
fn constraints_not_valid_then_validate_in_a_later_migration() {
    fires(
        "ALTER TABLE users ADD CONSTRAINT age_ck CHECK (age >= 0);",
        "constraint-missing-not-valid",
    );
    quiet("ALTER TABLE users ADD CONSTRAINT age_ck CHECK (age >= 0) NOT VALID;");
    // the second step of the documented remedy, in its own migration
    quiet("ALTER TABLE users VALIDATE CONSTRAINT age_ck;");
}

#[test]
fn foreign_keys_and_their_twins() {
    assert!(
        open("ALTER TABLE posts ADD CONSTRAINT posts_user_fk FOREIGN KEY (user_id) REFERENCES users (id);")
            .contains(&"adding-foreign-key-constraint".to_owned())
    );
    assert!(
        open("ALTER TABLE posts ADD FOREIGN KEY (user_id) REFERENCES users;")
            .contains(&"adding-foreign-key-constraint".to_owned())
    );
    quiet(
        "ALTER TABLE posts ADD CONSTRAINT posts_user_fk FOREIGN KEY (user_id) REFERENCES users (id) NOT VALID;",
    );
}

#[test]
fn harmless_statements_are_quiet() {
    quiet("");
    quiet("   \n\t\n");
    quiet("-- only\n-- comments\n");
    quiet("/* block */");
    quiet("CREATE TABLE t (id integer PRIMARY KEY, n text NOT NULL);");
    quiet("CREATE SCHEMA s; CREATE TYPE s.mood AS ENUM ('a', 'b');");
    quiet("COMMENT ON TABLE users IS 'DROP TABLE users;';");
    quiet("INSERT INTO notes (body) VALUES ('ALTER TABLE users DROP COLUMN x;');");
}

// ---- "existing table" --------------------------------------------------------------------------------------------

#[test]
fn a_table_created_in_the_same_migration_is_not_existing() {
    // contract (docs/lint.md): a table created in the same migration gets no index, NOT VALID or default findings
    for sql in [
        "CREATE TABLE \"public\".\"n\" (c integer);\nCREATE INDEX i ON \"public\".\"n\" (c);",
        "CREATE TABLE public.n (c integer);\nCREATE INDEX i ON public.n (c);",
        "CREATE TABLE n (c integer);\nALTER TABLE n ADD CONSTRAINT k CHECK (c > 0);",
        "CREATE TABLE n (c integer);\nALTER TABLE n ADD CONSTRAINT f FOREIGN KEY (c) REFERENCES u (id);",
        "CREATE TABLE n (c integer);\nALTER TABLE n ADD COLUMN d uuid DEFAULT gen_random_uuid();",
    ] {
        quiet(sql);
    }
}

#[test]
fn a_table_in_another_schema_is_still_existing() {
    // contract: only the table created in this migration is new; b.n is another table
    fires(
        "CREATE TABLE a.n (c integer);\nCREATE INDEX i ON b.n (c);",
        "require-concurrent-index-creation",
    );
}

#[test]
fn a_table_created_after_the_index_is_still_existing() {
    fires(
        "CREATE INDEX i ON n (c);\nCREATE TABLE m (c integer);",
        "require-concurrent-index-creation",
    );
}

#[test]
fn a_table_created_in_an_earlier_migration_is_existing() {
    let dir = temp_dir("existing");
    write_migration(&dir, "0001_create", "CREATE TABLE n (c integer);\n");
    write_migration(&dir, "0002_index", "CREATE INDEX i ON n (c);\n");
    let reports = lint_migrations(&dir).unwrap();
    assert!(reports[0].report.unacknowledged.is_empty());
    assert_eq!(
        reports[1]
            .report
            .unacknowledged
            .iter()
            .map(|f| f.rule.as_str())
            .collect::<Vec<_>>(),
        ["require-concurrent-index-creation"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- acknowledgement placement and syntax ------------------------------------------------------------------------

#[test]
fn ack_in_a_run_of_comments_and_with_two_rules() {
    let sql = "-- why: product decision\n-- diesel-kit: allow ban-drop-column -- archived in s3\n-- reviewed\nALTER TABLE users DROP COLUMN legacy;";
    assert_eq!(acked(sql), ["ban-drop-column"]);
    let two = "ALTER TABLE t ADD COLUMN c integer NOT NULL REFERENCES u (id);";
    let both = format!(
        "-- diesel-kit: allow adding-required-field -- t is empty\n-- diesel-kit: allow adding-foreign-key-constraint -- t is empty\n{two}"
    );
    assert!(
        report(&both).unacknowledged.is_empty(),
        "{:?}",
        report(&both)
    );
    let one = format!("-- diesel-kit: allow adding-required-field -- t is empty\n{two}");
    assert_eq!(open(&one), ["adding-foreign-key-constraint"]);
    assert_eq!(acked(&one), ["adding-required-field"]);
}

#[test]
fn ack_reason_keeps_dashes_unicode_and_is_trimmed() {
    let r = report(
        "-- diesel-kit: allow ban-drop-table --   replaced by v2 -- see ADR-12 ✅ ñandú עברית  \nDROP TABLE t;",
    );
    assert_eq!(
        r.acknowledged[0].reason,
        "replaced by v2 -- see ADR-12 ✅ ñandú עברית"
    );
    // whitespace variants of the prefix
    for c in [
        "--diesel-kit: allow ban-drop-table -- x",
        "   --   diesel-kit:   allow\tban-drop-table\t--\tx",
        "-- diesel-kit:allow ban-drop-table -- x",
        "-- diesel-kit: allow ban-drop-table --x",
    ] {
        assert_eq!(
            acked(&format!("{c}\nDROP TABLE t;")),
            ["ban-drop-table"],
            "{c:?}"
        );
    }
}

#[test]
fn blank_reasons_do_not_acknowledge() {
    for c in [
        "-- diesel-kit: allow ban-drop-table --",
        "-- diesel-kit: allow ban-drop-table -- \t ",
        "-- diesel-kit: allow ban-drop-table -- \u{a0}\u{3000}",
    ] {
        let r = report(&format!("{c}\nDROP TABLE t;"));
        assert!(r.acknowledged.is_empty(), "{c:?}");
        assert_eq!(r.unacknowledged[0].rule, "ban-drop-table");
        assert!(r.unacknowledged[0].message.contains("reason"), "{c:?}");
    }
}

#[test]
fn ack_must_be_directly_above_and_only_for_the_next_statement() {
    let allow = "-- diesel-kit: allow ban-drop-table -- x";
    // blank line, whitespace-only line, block comment line in between
    fires(&format!("{allow}\n\nDROP TABLE t;"), "ban-drop-table");
    fires(&format!("{allow}\n   \nDROP TABLE t;"), "ban-drop-table");
    fires(
        &format!("{allow}\n/* note */\nDROP TABLE t;"),
        "ban-drop-table",
    );
    // two statements above
    assert_eq!(
        open(&format!("{allow}\nSELECT 1;\nDROP TABLE t;")),
        ["ban-drop-table"]
    );
    // a trailing comment is not above the next statement
    assert_eq!(
        open(&format!("SELECT 1; {allow}\nDROP TABLE t;")),
        ["ban-drop-table"]
    );
    // a multi-line statement is covered from its first line
    assert_eq!(
        acked(&format!("{allow}\nDROP TABLE\n  t;")),
        ["ban-drop-table"]
    );
}

#[test]
fn ack_does_not_reach_a_second_statement_on_the_same_line() {
    // contract: it covers only the next statement
    assert_eq!(
        open("-- diesel-kit: allow ban-drop-table -- x\nSELECT 1; DROP TABLE t;"),
        ["ban-drop-table"]
    );
}

#[test]
fn one_ack_covers_one_statement_even_on_one_line() {
    // contract: it covers only the next statement, so the second DROP stays open
    let r = report("-- diesel-kit: allow ban-drop-table -- x\nDROP TABLE a; DROP TABLE b;");
    assert_eq!((r.acknowledged.len(), r.unacknowledged.len()), (1, 1));
}

#[test]
fn ack_inside_a_string_literal_is_not_a_comment() {
    // contract: a line comment acknowledges; text inside a string literal is data
    let sql =
        "INSERT INTO notes VALUES ('\n-- diesel-kit: allow ban-drop-table -- x\n'); DROP TABLE t;";
    assert_eq!(open(sql), ["ban-drop-table"]);
}

#[test]
fn allow_lookalike_inside_a_string_literal_is_not_an_error() {
    // contract: unknown rule ids are errors in `allow` comments; a string literal is not a comment
    assert!(lint_sql("INSERT INTO notes VALUES ('\n-- diesel-kit: allow nope -- x\n');").is_ok());
}

#[test]
fn ack_inside_a_block_comment_does_not_acknowledge() {
    fires(
        "/*\n-- diesel-kit: allow ban-drop-table -- x\n*/\nDROP TABLE t;",
        "ban-drop-table",
    );
    fires(
        "/* -- diesel-kit: allow ban-drop-table -- x */\nDROP TABLE t;",
        "ban-drop-table",
    );
}

#[test]
fn malformed_allow_comments_are_errors_with_their_line() {
    assert_eq!(
        lint_sql("SELECT 1;\n\n-- diesel-kit: allow ban-drop-tables -- x\nDROP TABLE t;"),
        Err(LintError::UnknownRule {
            line: 3,
            rule: "ban-drop-tables".into()
        })
    );
    // squawk names that diesel-kit does not enforce are unknown here
    assert!(matches!(
        lint_sql("-- diesel-kit: allow prefer-robust-stmts -- x\nSELECT 1;"),
        Err(LintError::UnknownRule { .. })
    ));
    for bad in [
        "-- diesel-kit: allow ban-drop-table ban-drop-column -- x",
        "-- diesel-kit: allow  -- x",
        "-- diesel-kit: deny ban-drop-table -- x",
        "-- diesel-kit:",
        "-- diesel-kit: allow ban-drop-table - x",
    ] {
        assert_eq!(
            lint_sql(&format!("{bad}\nDROP TABLE t;")),
            Err(LintError::BadComment { line: 1 }),
            "{bad:?}"
        );
    }
    // the error is the same even when no statement follows it
    assert!(lint_sql("-- diesel-kit: allow nope -- x").is_err());
    // case variants of a known id are not that id
    assert!(lint_sql("-- diesel-kit: allow BAN-DROP-TABLE -- x\nDROP TABLE t;").is_err());
    // errors carry a readable message
    let e = lint_sql("-- diesel-kit: allow nope -- x").unwrap_err();
    assert!(e.to_string().contains("nope"));
}

#[test]
fn squawk_ignore_forms_never_acknowledge() {
    for c in [
        "-- squawk-ignore ban-drop-table",
        "-- squawk-ignore",
        "/* squawk-ignore ban-drop-table */",
        "-- squawk-ignore-file",
        "--squawk-ignore ban-drop-table, ban-drop-column",
    ] {
        fires(&format!("{c}\nDROP TABLE t;"), "ban-drop-table");
    }
    fires(
        "-- squawk-ignore-file\n\nALTER TABLE t ADD COLUMN c int NOT NULL;",
        "adding-required-field",
    );
}

// ---- statement splitting and line numbers ------------------------------------------------------------------------

#[test]
fn finding_lines_point_at_the_statement_start() {
    let r = report(
        "SELECT 1;\n\n-- c\nALTER TABLE t\n  DROP COLUMN c;\nCREATE INDEX i ON t (c); DROP TABLE u;",
    );
    let lines: Vec<(String, usize)> = r
        .unacknowledged
        .into_iter()
        .map(|f| (f.rule, f.line))
        .collect();
    assert!(lines.contains(&("ban-drop-column".into(), 4)), "{lines:?}");
    assert!(
        lines.contains(&("require-concurrent-index-creation".into(), 6)),
        "{lines:?}"
    );
    assert!(lines.contains(&("ban-drop-table".into(), 6)), "{lines:?}");
    assert_eq!(lines.len(), 3);
}

#[test]
fn semicolons_in_strings_and_bodies_do_not_split_statements() {
    quiet("INSERT INTO t VALUES ('a; DROP TABLE t;');");
    quiet("INSERT INTO t VALUES ($q$; DROP TABLE t; $q$);");
    quiet("CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ SELECT 1; $$;");
    quiet("SELECT 1; -- ; DROP TABLE t;\n");
    quiet("SELECT 1; /* ; DROP TABLE t; */");
    // the statement after them is still seen
    fires(
        "INSERT INTO t VALUES ('a;b');\nDROP TABLE t;",
        "ban-drop-table",
    );
}

#[test]
fn crlf_and_missing_trailing_newline() {
    let r = report(
        "-- diesel-kit: allow ban-drop-table -- crlf file\r\nDROP TABLE t;\r\nALTER TABLE u DROP COLUMN c;\r\n",
    );
    assert_eq!(r.acknowledged[0].reason, "crlf file");
    assert_eq!(r.unacknowledged[0].rule, "ban-drop-column");
    assert_eq!(r.unacknowledged[0].line, 3);
    fires("DROP TABLE t", "ban-drop-table");
}

#[test]
fn a_lone_carriage_return_ends_a_comment_like_in_postgres() {
    // PostgreSQL ends `--` comments at \r too (scan.l: newline [\n\r]), so this DROP runs and must be flagged
    fires("-- note\rDROP TABLE t;", "ban-drop-table");
}

#[test]
fn several_statements_on_one_line_each_get_their_finding() {
    assert_eq!(
        open("ALTER TABLE t ADD COLUMN c int NOT NULL; ALTER TABLE t DROP COLUMN d; DROP TABLE u;"),
        ["adding-required-field", "ban-drop-column", "ban-drop-table"]
    );
}

// ---- unparsable statements ---------------------------------------------------------------------------------------

#[test]
fn unparsable_statements_fail_closed_and_are_acknowledgeable() {
    fires("CREATE FOO BAR;", "unparsable-statement");
    fires("SELEC 1;", "unparsable-statement");
    // a NUL byte after a dangerous statement: the DROP is still reported
    assert!(open("DROP TABLE t;\0").contains(&"ban-drop-table".to_owned()));
}

#[test]
fn unparsable_ack_covers_only_its_statement() {
    // two broken statements on separate lines need two acknowledgements
    let sql =
        "-- diesel-kit: allow unparsable-statement -- vendor syntax\nCREATE FOO;\nCREATE BAR;";
    let r = report(sql);
    assert_eq!(r.acknowledged.len(), 1, "{r:?}");
    assert_eq!(r.unacknowledged.len(), 1, "{r:?}");
    assert_eq!(r.unacknowledged[0].rule, "unparsable-statement");
    assert_eq!(r.unacknowledged[0].line, 3);
}

#[test]
fn an_unparsable_multiline_statement_is_acknowledged_from_its_first_line() {
    let sql = "-- diesel-kit: allow unparsable-statement -- checked by hand\nCREATE FOO\n  BAR\n  BAZ;\nSELECT 1;";
    let r = report(sql);
    assert!(r.unacknowledged.is_empty(), "{r:?}");
    assert_eq!(r.acknowledged.len(), 1);
}

#[test]
fn an_unparsable_ack_does_not_hide_other_rules() {
    let r = report("-- diesel-kit: allow unparsable-statement -- x\nDROP TABLE t;");
    assert_eq!(r.unacknowledged[0].rule, "ban-drop-table");
}

// ---- hostile input -----------------------------------------------------------------------------------------------

#[test]
fn hostile_text_never_panics() {
    let long_ident = "x".repeat(100_000);
    let inputs = [
        "\0\0\0".to_owned(),
        "\u{feff}SELECT 1;".to_owned(),
        "'".to_owned(),
        "$$".to_owned(),
        "/*".to_owned(),
        "/* /* */".to_owned(),
        "\"".to_owned(),
        ";;;;;".to_owned(),
        "-- diesel-kit: allow ban-drop-table -- x".to_owned(),
        "--".to_owned(),
        "\r\r\n\n\r".to_owned(),
        "🦀; DROP TABLE 🦀;".to_owned(),
        "e\u{301}\u{301}\u{301} ; DROP TABLE \"é\";".to_owned(),
        format!("DROP TABLE {long_ident};"),
        format!("SELECT '{}';", "x".repeat(1_000_000)),
        "DROP TABLE t;\n".repeat(2_000),
        "-- diesel-kit: allow ban-drop-table -- x\n".repeat(10_000),
        "CREATE FOO;\n".repeat(2_000),
        format!(
            "SELECT 1 IN ({});",
            (0..20_000)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ),
    ];
    for sql in &inputs {
        let _ = lint_sql(sql);
    }
    assert_eq!(open(&"DROP TABLE t;\n".repeat(2_000)).len(), 2_000);
}

#[test]
#[ignore = "child of deeply_nested_sql_does_not_abort"]
fn child_deep_nesting() {
    let parens = format!("SELECT {}1{};", "(".repeat(5_000), ")".repeat(5_000));
    let _ = lint_sql(&parens);
    let chain = format!("SELECT {};", vec!["1"; 20_000].join(" + "));
    let _ = lint_sql(&chain);
}

#[test]
fn deeply_nested_sql_does_not_abort() {
    // contract: hostile input never crashes the library; a migration with a long expression must not abort the CLI
    let out = run_child("child_deep_nesting");
    assert!(
        out.status.success(),
        "aborted: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "child of the_library_never_prints"]
fn child_prints_nothing() {
    println!("<<BEGIN>>");
    let _ = lint_sql("DROP TABLE t; CREATE FOO; -- diesel-kit: allow nope -- x\n");
    let _ = lint_sql("-- diesel-kit: allow nope -- x\nDROP TABLE t;");
    let _ = lint_sql("-- diesel-kit: allow ban-drop-table\nDROP TABLE t;");
    let _ = lint_migrations("/nonexistent/diesel-kit");
    let m = Model::new().with_table(users());
    let first = generate::plan(None, &m, None).unwrap().unwrap();
    let _ = generate::plan(
        Some(&first.snapshot),
        &Model::new(),
        Some(&mut AlwaysCreate),
    );
    println!("<<END>>");
}

#[test]
fn the_library_never_prints() {
    let out = run_child("child_prints_nothing");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let inner = stdout
        .split_once("<<BEGIN>>\n")
        .and_then(|(_, r)| r.split_once("<<END>>"))
        .map(|(i, _)| i)
        .expect("markers");
    assert_eq!(inner, "");
    assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "");
}

// ---- lint_migrations on the file system --------------------------------------------------------------------------

#[test]
fn lint_migrations_io_errors() {
    assert!(matches!(
        lint_migrations("/nonexistent/diesel-kit/migrations"),
        Err(LintError::Io(_))
    ));
    let dir = temp_dir("io");
    std::fs::write(dir.join("file"), "x").unwrap();
    assert!(matches!(
        lint_migrations(dir.join("file")),
        Err(LintError::Io(_))
    ));
    write_migration(&dir, "0001_bad", [0x44, 0x52, 0xff, 0xfe, b';']);
    assert!(matches!(lint_migrations(&dir), Err(LintError::Io(_))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lint_migrations_empty_and_non_migration_entries() {
    let dir = temp_dir("entries");
    assert_eq!(lint_migrations(&dir).unwrap(), []);
    std::fs::write(dir.join("README.md"), "DROP TABLE t;").unwrap();
    std::fs::write(dir.join("migration.sql"), "DROP TABLE t;").unwrap();
    std::fs::create_dir_all(dir.join("0001_empty")).unwrap();
    std::fs::create_dir_all(dir.join("0002_dir_named_like_the_file/migration.sql")).unwrap();
    write_migration(&dir, "0003_ok", "");
    let r = lint_migrations(&dir).unwrap();
    assert_eq!(folder_names(&r), ["0003_ok"]);
    assert!(r[0].report.unacknowledged.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lint_migrations_order_and_bad_comment_propagation() {
    let dir = temp_dir("order");
    for n in ["0010_j", "0002_b", "0001_a", "0100_k"] {
        write_migration(&dir, n, format!("DROP TABLE {};", &n[5..]));
    }
    let r = lint_migrations(&dir).unwrap();
    assert_eq!(folder_names(&r), ["0001_a", "0002_b", "0010_j", "0100_k"]);
    assert!(r.iter().all(|m| m.report.unacknowledged.len() == 1));
    write_migration(
        &dir,
        "0101_bad",
        "-- diesel-kit: allow nope -- x\nSELECT 1;",
    );
    // decision: errors from a migration carry its file (`LintError::InFile`)
    match lint_migrations(&dir) {
        Err(LintError::InFile { file, error }) => {
            assert!(file.ends_with("0101_bad/migration.sql"));
            assert!(matches!(*error, LintError::UnknownRule { line: 1, .. }));
        }
        other => panic!("{other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_hand_edited_ack_in_a_generated_migration_is_honoured() {
    let dir = temp_dir("handedit");
    let base = Model::new().with_table(users());
    generate::generate(&dir, "init", &base, None)
        .unwrap()
        .unwrap();
    let mut changed = Model::new().with_table(
        Table::new(ObjectName::public("users"))
            .column(Column::new("id", SqlType::Integer).not_null())
            .column(Column::new("org_id", SqlType::Integer))
            .primary_key(PrimaryKey::new(["id"])),
    );
    changed = changed.with_table(orgs());
    let g = generate::generate(&dir, "drop email", &changed, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        g.lint
            .unacknowledged
            .iter()
            .map(|f| f.rule.as_str())
            .collect::<Vec<_>>(),
        ["ban-drop-column"]
    );
    // what generate returns is what check would read back
    let back = lint_migrations(&dir).unwrap();
    assert_eq!(back.last().unwrap().report, g.lint);
    let file = g.path.join("migration.sql");
    let sql = std::fs::read_to_string(&file).unwrap();
    let edited = sql.replacen(
        "ALTER TABLE",
        "-- diesel-kit: allow ban-drop-column -- email moved to contacts\nALTER TABLE",
        1,
    );
    std::fs::write(&file, edited).unwrap();
    let back = lint_migrations(&dir).unwrap();
    let last = &back.last().unwrap().report;
    assert!(last.unacknowledged.is_empty(), "{last:?}");
    assert_eq!(last.acknowledged[0].reason, "email moved to contacts");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- plan / generate on real schema changes ----------------------------------------------------------------------

fn users() -> Table {
    Table::new(ObjectName::public("users"))
        .column(Column::new("id", SqlType::Integer).not_null())
        .column(Column::new("email", SqlType::Text))
        .column(Column::new("org_id", SqlType::Integer))
        .primary_key(PrimaryKey::new(["id"]))
}

fn orgs() -> Table {
    Table::new(ObjectName::public("orgs"))
        .column(Column::new("id", SqlType::Integer).not_null())
        .primary_key(PrimaryKey::new(["id"]))
}

/// Unacknowledged rules of the migration from `users + orgs` to `users' + orgs` (and `extra`).
fn plan_rules(new_users: Table, extra: Option<Table>) -> Vec<String> {
    let base = Model::new().with_table(users()).with_table(orgs());
    let first = generate::plan(None, &base, None).unwrap().unwrap();
    assert!(first.lint.unacknowledged.is_empty(), "{}", first.sql);
    let mut new = Model::new().with_table(new_users).with_table(orgs());
    if let Some(t) = extra {
        new = new.with_table(t);
    }
    let m = generate::plan(Some(&first.snapshot), &new, Some(&mut AlwaysCreate))
        .unwrap()
        .unwrap();
    // the report is exactly the lint of the SQL it rendered
    assert_eq!(m.lint, lint_sql(&m.sql).unwrap());
    let mut r: Vec<String> = m.lint.unacknowledged.into_iter().map(|f| f.rule).collect();
    r.sort();
    r.dedup();
    r
}

fn users_with(f: impl FnOnce(Table) -> Table) -> Table {
    f(users())
}

#[test]
fn plan_flags_each_dangerous_schema_change() {
    let cases: Vec<(&str, Table)> = vec![
        (
            "ban-drop-column",
            Table::new(ObjectName::public("users"))
                .column(Column::new("id", SqlType::Integer).not_null())
                .column(Column::new("org_id", SqlType::Integer))
                .primary_key(PrimaryKey::new(["id"])),
        ),
        (
            "changing-column-type",
            Table::new(ObjectName::public("users"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .column(Column::new("email", SqlType::Text))
                .column(Column::new("org_id", SqlType::Integer))
                .primary_key(PrimaryKey::new(["id"])),
        ),
        (
            "adding-not-nullable-field",
            Table::new(ObjectName::public("users"))
                .column(Column::new("id", SqlType::Integer).not_null())
                .column(Column::new("email", SqlType::Text).not_null())
                .column(Column::new("org_id", SqlType::Integer))
                .primary_key(PrimaryKey::new(["id"])),
        ),
        (
            "adding-required-field",
            users_with(|t| t.column(Column::new("age", SqlType::Integer).not_null())),
        ),
        (
            "adding-field-with-default",
            users_with(|t| {
                t.column(Column::new("token", SqlType::Uuid).default_sql("gen_random_uuid()"))
            }),
        ),
        (
            "require-concurrent-index-creation",
            users_with(|t| {
                t.index(Index::new(
                    "users_email_idx",
                    [IndexColumn::column("email")],
                ))
            }),
        ),
        (
            "constraint-missing-not-valid",
            users_with(|t| t.check(Check::new("users_id_ck", "id > 0"))),
        ),
        (
            "adding-foreign-key-constraint",
            users_with(|t| {
                t.foreign_key(ForeignKey::new(
                    ["org_id"],
                    ObjectName::public("orgs"),
                    ["id"],
                ))
            }),
        ),
    ];
    for (rule, t) in cases {
        let got = plan_rules(t, None);
        assert!(got.contains(&rule.to_owned()), "{rule}: got {got:?}");
    }
}

#[test]
fn plan_flags_a_dropped_table() {
    let base = Model::new().with_table(users()).with_table(orgs());
    let first = generate::plan(None, &base, None).unwrap().unwrap();
    let m = generate::plan(
        Some(&first.snapshot),
        &Model::new().with_table(users()),
        Some(&mut AlwaysCreate),
    )
    .unwrap()
    .unwrap();
    assert!(
        m.lint
            .unacknowledged
            .iter()
            .any(|f| f.rule == "ban-drop-table")
    );
}

#[test]
fn plan_safe_changes_have_no_findings() {
    // nullable column, NOT NULL with a constant default, a brand-new table with index, unique, check and FKs
    let new_table = Table::new(ObjectName::public("posts"))
        .column(Column::new("id", SqlType::Integer).not_null())
        .column(Column::new("user_id", SqlType::Integer).not_null())
        .column(
            Column::new("title", SqlType::Text)
                .not_null()
                .default_literal(""),
        )
        .column(Column::new("token", SqlType::Uuid).default_sql("gen_random_uuid()"))
        .primary_key(PrimaryKey::new(["id"]))
        .unique(Unique::new(["title"]))
        .index(Index::new(
            "posts_user_idx",
            [IndexColumn::column("user_id")],
        ))
        .check(Check::new("posts_id_ck", "id > 0"))
        .foreign_key(ForeignKey::new(
            ["user_id"],
            ObjectName::public("users"),
            ["id"],
        ));
    let got = plan_rules(
        users_with(|t| {
            t.column(Column::new("nick", SqlType::Text)).column(
                Column::new("score", SqlType::Integer)
                    .not_null()
                    .default_literal(0_i64),
            )
        }),
        Some(new_table),
    );
    assert_eq!(got, Vec::<String>::new());
}

#[test]
fn plan_first_migration_of_a_big_schema_is_clean() {
    let mut m = Model::new();
    for i in 0..30 {
        let name = format!("t{i}");
        let mut t = Table::new(ObjectName::public(&name))
            .column(Column::new("id", SqlType::Integer).not_null())
            .column(
                Column::new("v", SqlType::Integer)
                    .not_null()
                    .default_literal(1_i64),
            )
            .primary_key(PrimaryKey::new(["id"]))
            .index(Index::new(
                format!("{name}_v_idx"),
                [IndexColumn::column("v")],
            ))
            .check(Check::new(format!("{name}_ck"), "v > 0"));
        if i > 0 {
            t = t
                .column(Column::new("parent", SqlType::Integer))
                .foreign_key(ForeignKey::new(
                    ["parent"],
                    ObjectName::public(format!("t{}", i - 1)),
                    ["id"],
                ));
        }
        m = m.with_table(t);
    }
    let first = generate::plan(None, &m, None).unwrap().unwrap();
    assert!(
        first.lint.unacknowledged.is_empty(),
        "{:?}",
        first.lint.unacknowledged
    );
}

/// Deterministic xorshift.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % (n as u64)).unwrap()
    }
}

#[test]
fn random_safe_only_evolutions_have_no_findings() {
    let mut problems = Vec::new();
    for seed in 0..120_u64 {
        let mut rng = Rng(0x5EED_0000 ^ (seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1));
        let mut tables = vec![users(), orgs()];
        let mut snap = None;
        let model_of = |ts: &[Table]| ts.iter().cloned().fold(Model::new(), Model::with_table);
        for step in 0..6 {
            if step > 0 {
                let k = tables.len();
                match rng.below(4) {
                    0 => {
                        let i = rng.below(k);
                        let col = format!("c{step}");
                        tables[i] = tables[i].clone().column(Column::new(col, SqlType::Text));
                    }
                    1 => {
                        let i = rng.below(k);
                        let col = format!("c{step}");
                        tables[i] = tables[i].clone().column(
                            Column::new(col, SqlType::Integer)
                                .not_null()
                                .default_literal(i64::try_from(rng.below(100)).unwrap()),
                        );
                    }
                    _ => {
                        let name = format!("n{step}");
                        let target = tables[rng.below(k)].name.clone();
                        tables.push(
                            Table::new(ObjectName::public(&name))
                                .column(Column::new("id", SqlType::Integer).not_null())
                                .column(Column::new("r", SqlType::Integer))
                                .primary_key(PrimaryKey::new(["id"]))
                                .index(Index::new(
                                    format!("{name}_r_idx"),
                                    [IndexColumn::column("r")],
                                ))
                                .check(Check::new(format!("{name}_ck"), "id > 0"))
                                .foreign_key(ForeignKey::new(["r"], target, ["id"])),
                        );
                    }
                }
            }
            let m = generate::plan(snap.as_ref(), &model_of(&tables), None)
                .unwrap()
                .unwrap();
            if !m.lint.unacknowledged.is_empty() {
                problems.push(format!(
                    "seed {seed} step {step}: {:?}\n{}",
                    m.lint.unacknowledged, m.sql
                ));
            }
            snap = Some(m.snapshot);
        }
    }
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}
