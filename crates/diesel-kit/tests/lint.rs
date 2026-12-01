//! One test per rule that triggers it and one that does not, plus the acknowledgement syntax.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::assert_is_empty,
    reason = "tests"
)]

use diesel_kit::generate;
use diesel_kit::lint::{LintError, lint_sql};
use diesel_kit::model::{ObjectName, SqlObject, SqlObjectKind};

fn rules(sql: &str) -> Vec<String> {
    lint_sql(sql)
        .unwrap()
        .unacknowledged
        .into_iter()
        .map(|f| f.rule)
        .collect()
}

#[track_caller]
fn fires(sql: &str, rule: &str) {
    assert_eq!(rules(sql), [rule], "{sql}");
}

#[track_caller]
fn quiet(sql: &str) {
    assert_eq!(rules(sql), Vec::<String>::new(), "{sql}");
}

#[test]
fn adding_required_field() {
    fires(
        "ALTER TABLE t ADD COLUMN c integer NOT NULL;",
        "adding-required-field",
    );
    quiet("ALTER TABLE t ADD COLUMN c integer NOT NULL DEFAULT 0;");
    quiet("ALTER TABLE t ADD COLUMN c integer;");
}

#[test]
fn adding_not_nullable_field() {
    fires(
        "ALTER TABLE t ALTER COLUMN c SET NOT NULL;",
        "adding-not-nullable-field",
    );
    quiet("ALTER TABLE t ALTER COLUMN c DROP NOT NULL;");
}

#[test]
fn ban_drop_column() {
    fires("ALTER TABLE t DROP COLUMN c;", "ban-drop-column");
    quiet("ALTER TABLE t ADD COLUMN c integer;");
}

#[test]
fn ban_drop_table() {
    fires("DROP TABLE t;", "ban-drop-table");
    quiet("DROP INDEX i;");
}

#[test]
fn changing_column_type() {
    fires(
        "ALTER TABLE t ALTER COLUMN c SET DATA TYPE bigint;",
        "changing-column-type",
    );
    quiet("ALTER TABLE t ALTER COLUMN c SET DEFAULT 1;");
}

#[test]
fn adding_field_with_default() {
    fires(
        "ALTER TABLE t ADD COLUMN c double precision DEFAULT random();",
        "adding-field-with-default",
    );
    quiet("ALTER TABLE t ADD COLUMN c integer DEFAULT 1;");
}

#[test]
fn require_concurrent_index_creation() {
    fires(
        "CREATE INDEX i ON t (c);",
        "require-concurrent-index-creation",
    );
    quiet("CREATE INDEX CONCURRENTLY i ON t (c);");
    // a table created in the same migration is not an existing table
    quiet("CREATE TABLE n (c integer);\nCREATE INDEX i ON n (c);");
}

#[test]
fn constraint_missing_not_valid() {
    fires(
        "ALTER TABLE t ADD CONSTRAINT k CHECK (c > 0);",
        "constraint-missing-not-valid",
    );
    quiet("ALTER TABLE t ADD CONSTRAINT k CHECK (c > 0) NOT VALID;");
    quiet("CREATE TABLE n (c integer);\nALTER TABLE n ADD CONSTRAINT k CHECK (c > 0);");
}

#[test]
fn adding_foreign_key_constraint() {
    let fk = "ALTER TABLE t ADD CONSTRAINT k FOREIGN KEY (c) REFERENCES u (id)";
    assert!(rules(&format!("{fk};")).contains(&"adding-foreign-key-constraint".to_owned()));
    quiet(&format!("{fk} NOT VALID;"));
}

#[test]
fn allow_comment_acknowledges_with_a_reason() {
    let r =
        lint_sql("-- diesel-kit: allow ban-drop-table -- replaced by u\nDROP TABLE t;").unwrap();
    assert!(r.unacknowledged.is_empty());
    assert_eq!(r.acknowledged[0].reason, "replaced by u");
    assert_eq!(r.acknowledged[0].finding.line, 2);
}

#[test]
fn allow_comment_without_reason_is_still_a_finding() {
    let r = lint_sql("-- diesel-kit: allow ban-drop-table\nDROP TABLE t;").unwrap();
    assert!(r.acknowledged.is_empty());
    assert!(r.unacknowledged[0].message.contains("no reason"));
    quiet_after("-- diesel-kit: allow ban-drop-table --   \nDROP TABLE t;");
}

fn quiet_after(sql: &str) {
    assert_eq!(rules(sql), ["ban-drop-table"]);
}

#[test]
fn allow_comment_only_covers_the_next_statement_and_its_rule() {
    // other rule, blank line in between, and a later statement are not covered
    fires(
        "-- diesel-kit: allow ban-drop-column -- x\nDROP TABLE t;",
        "ban-drop-table",
    );
    fires(
        "-- diesel-kit: allow ban-drop-table -- x\n\nDROP TABLE t;",
        "ban-drop-table",
    );
    assert_eq!(
        rules("-- diesel-kit: allow ban-drop-table -- x\nDROP TABLE a;\nDROP TABLE b;").len(),
        1
    );
}

#[test]
fn bad_allow_comments_are_errors() {
    assert_eq!(
        lint_sql("-- diesel-kit: allow nope -- x\nSELECT 1;"),
        Err(LintError::UnknownRule {
            line: 1,
            rule: "nope".into()
        })
    );
    for bad in [
        "-- diesel-kit: permit ban-drop-table -- x",
        "-- diesel-kit: allow",
        "-- diesel-kit:allowban-drop-table",
    ] {
        assert_eq!(
            lint_sql(&format!("{bad}\nSELECT 1;")),
            Err(LintError::BadComment { line: 1 }),
            "{bad}"
        );
    }
}

#[test]
fn lint_migrations_reads_every_folder_in_order() {
    let dir = std::env::temp_dir().join(format!("diesel-kit-lint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, sql) in [("0002_b", "DROP TABLE t;"), ("0001_a", "SELECT 1;")] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("migration.sql"), sql).unwrap();
    }
    let reports = diesel_kit::lint::lint_migrations(&dir).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].report.unacknowledged.is_empty());
    assert_eq!(reports[1].report.unacknowledged[0].rule, "ban-drop-table");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_reports_the_findings_of_the_migration_it_renders() {
    use diesel_kit::schema;
    let a = schema! { table a { id: uuid().primary_key() } };
    let first = generate::plan(None, &a, None).unwrap().unwrap();
    assert!(first.lint.unacknowledged.is_empty());
    let b = schema! { table b { id: uuid().primary_key() } };
    let drop = generate::plan(Some(&first.snapshot), &b, Some(&mut generate::AlwaysCreate))
        .unwrap()
        .unwrap();
    assert_eq!(drop.lint.unacknowledged[0].rule, "ban-drop-table");
}

#[test]
fn squawk_ignore_does_not_acknowledge() {
    fires(
        "-- squawk-ignore ban-drop-table\nDROP TABLE t;",
        "ban-drop-table",
    );
    fires(
        "-- squawk-ignore-file ban-drop-table\nDROP TABLE t;",
        "ban-drop-table",
    );
    fires(
        "DROP TABLE t; -- squawk-ignore ban-drop-table",
        "ban-drop-table",
    );
}

#[test]
fn an_unparsable_statement_is_a_finding_and_plan_still_succeeds() {
    let bad = "CREATE FOO BAR BAZ;";
    fires(bad, "unparsable-statement");
    let r = lint_sql(&format!(
        "-- diesel-kit: allow unparsable-statement -- hand-checked\n{bad}"
    ))
    .unwrap();
    assert!(r.unacknowledged.is_empty());
    assert_eq!(r.acknowledged[0].finding.rule, "unparsable-statement");
    // statements around it are still linted
    assert_eq!(
        rules(&format!("DROP TABLE t;\n{bad}\nDROP TABLE u;")).len(),
        3
    );

    let m = diesel_kit::Model::new().with_object(SqlObject::new(
        ObjectName::new("public", "x"),
        SqlObjectKind::Other,
        bad,
    ));
    let mig = generate::plan(None, &m, None).unwrap().unwrap();
    assert_eq!(mig.lint.unacknowledged[0].rule, "unparsable-statement");
}

#[test]
fn the_prefix_is_case_and_space_tolerant_and_lookalikes_are_errors() {
    for ok in [
        "-- DIESEL-KIT: ALLOW ban-drop-table -- x",
        "-- diesel-kit : allow ban-drop-table -- x",
    ] {
        let r = lint_sql(&format!("{ok}\nDROP TABLE t;")).unwrap();
        assert_eq!(r.acknowledged.len(), 1, "{ok}");
    }
    assert_eq!(
        lint_sql("-- diesel-kit allow ban-drop-table -- x\nSELECT 1;"),
        Err(LintError::BadComment { line: 1 })
    );
    assert!(lint_sql("-- diesel-kit migration notes\nSELECT 1;").is_ok());
}

#[test]
fn a_bom_is_ignored_and_new_tables_exempt_defaults() {
    assert!(
        lint_sql("\u{feff}-- diesel-kit: allow ban-drop-table -- x\nDROP TABLE t;")
            .unwrap()
            .unacknowledged
            .is_empty()
    );
    quiet("CREATE TABLE n (c integer);\nALTER TABLE n ADD COLUMN d integer NOT NULL;");
    fires(
        "CREATE TABLE a.n (c integer);\nALTER TABLE b.n ADD COLUMN d integer NOT NULL;",
        "adding-required-field",
    );
}

#[test]
fn statements_over_the_limits_are_unparsable_not_aborts() {
    let deep = format!(
        "SELECT {}1{};",
        "(".repeat(diesel_kit::lint::MAX_NESTING + 1),
        ")".repeat(diesel_kit::lint::MAX_NESTING + 1)
    );
    fires(&deep, "unparsable-statement");
    let chain = format!("SELECT {};", vec!["1"; 45_000].join(" + "));
    assert!(lint_sql(&chain).is_ok());
    let long = format!(
        "SELECT {};",
        vec!["1"; diesel_kit::lint::MAX_STATEMENT_TOKENS].join(",")
    );
    fires(&long, "unparsable-statement");
}

#[test]
fn lint_migrations_orders_numerically_and_names_the_file() {
    let dir = std::env::temp_dir().join(format!("diesel-kit-lint-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, sql) in [
        ("10_b", "SELECT 1;"),
        ("9_a", "SELECT 2;"),
        ("notes", "DROP TABLE x;"),
        ("x_y", "DROP TABLE x;"),
    ] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("migration.sql"), sql).unwrap();
    }
    let names: Vec<_> = diesel_kit::lint::lint_migrations(&dir)
        .unwrap()
        .iter()
        .map(|m| {
            m.file
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["9_a", "10_b"]);
    std::fs::write(
        dir.join("10_b/migration.sql"),
        "-- diesel-kit: allow nope -- x\n",
    )
    .unwrap();
    assert!(matches!(
        diesel_kit::lint::lint_migrations(&dir),
        Err(LintError::InFile { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_transaction_directive_is_valid_only_as_the_first_non_blank_line() {
    for ok in [
        "-- diesel-kit: no-transaction\nCREATE INDEX CONCURRENTLY i ON t (a);",
        "\n\n  -- DIESEL-KIT : No-Transaction  \nSELECT 1;",
        "\u{feff}-- diesel-kit: no-transaction\nSELECT 1;",
    ] {
        assert!(lint_sql(ok).unwrap().unacknowledged.is_empty(), "{ok}");
    }
    for bad in [
        "SELECT 1;\n-- diesel-kit: no-transaction\nSELECT 2;",
        "-- some note\n-- diesel-kit: no-transaction\nSELECT 1;",
        "/* x */ -- diesel-kit: no-transaction\nSELECT 1;",
    ] {
        assert!(
            matches!(lint_sql(bad), Err(LintError::BadComment { .. })),
            "{bad}"
        );
    }
    assert_eq!(
        lint_sql("-- diesel-kit: no-transaction\n-- diesel-kit: no-transaction\nSELECT 1;"),
        Err(LintError::BadComment { line: 2 })
    );
    assert_eq!(
        lint_sql("-- diesel-kit: no-transactions\nSELECT 1;"),
        Err(LintError::BadComment { line: 1 })
    );
}

#[test]
fn e_strings_end_at_the_real_quote_so_semicolons_and_comments_inside_stay_inside() {
    // `\'` does not close an E string: the `-- diesel-kit: bogus` below is string data, not a (bad) comment
    for sql in [
        "SELECT E'it\\'s; DROP TABLE t; -- diesel-kit: bogus';",
        "SELECT e'a\\\\'; SELECT 1;",
    ] {
        assert!(lint_sql(sql).is_ok(), "{sql}");
    }
    // `\\` is a backslash, so the quote after it closes the string and the DROP is a real statement
    assert_eq!(rules("SELECT E'a\\\\'; DROP TABLE t;"), ["ban-drop-table"]);
    // plain and U& strings have no backslash escapes
    assert_eq!(rules("SELECT U&'a\\'; DROP TABLE t;"), ["ban-drop-table"]);
}
