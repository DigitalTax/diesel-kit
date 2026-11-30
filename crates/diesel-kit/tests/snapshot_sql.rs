//! Snapshot SQL normalization and literal defaults (`docs/snapshot.md`, "SQL normalization"): spellings of the same
//! SQL compare equal, and nothing that changes what the SQL means is ever merged or rewritten.
//!
//! The PostgreSQL checks run only with `DIESEL_KIT_PG_CONTAINER=<name of a running postgres:15 container>`, for
//! example `docker run --rm -d --name dk3-pg15 -e POSTGRES_PASSWORD=x postgres:15-alpine`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::format_collect,
    clippy::semicolon_if_nothing_returned,
    reason = "tests"
)]

mod common;

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::known_failure;
use diesel_kit::model::{
    Check, Column, Index, IndexColumn, Literal, Model, ObjectName, SqlType, Table,
};
use diesel_kit::schema;
use diesel_kit::snapshot::{Snapshot, SnapshotError, SnapshotErrorKind as K};

// ---- helpers ---------------------------------------------------------------------------------------------------

fn table() -> Table {
    Table::new(ObjectName::public("t")).column(Column::new("a", SqlType::Integer))
}

fn one(t: Table) -> Result<Snapshot, SnapshotError> {
    Snapshot::new(&Model::new().with_table(t), None)
}

/// The normalized form of `sql` used as a check expression.
fn norm(sql: &str) -> String {
    match one(table().check(Check::new("c", sql))) {
        Ok(s) => s.model.tables[0].checks[0].expression.clone(),
        Err(e) => panic!("{sql:?} rejected: {e}"),
    }
}

/// The default as stored in the snapshot.
fn default_of(col: Column) -> String {
    let s = one(Table::new(ObjectName::public("t")).column(col)).unwrap();
    let doc = s.to_json().unwrap();
    let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
    v["schema"]["tables"][0]["columns"][0]["default"]["sql"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn lit(l: Literal) -> String {
    default_of(Column::new("c", SqlType::Text).default_literal(l))
}

fn assert_same(class: &[&str]) {
    let first = norm(class[0]);
    for sql in &class[1..] {
        assert_eq!(
            norm(sql),
            first,
            "{sql:?} and {:?} must normalize the same",
            class[0]
        );
    }
    // idempotent
    assert_eq!(norm(&first), first, "not idempotent on {first:?}");
}

fn assert_distinct(a: &str, b: &str) {
    assert_ne!(norm(a), norm(b), "{a:?} and {b:?} mean different things");
}

// ---- equivalence classes ---------------------------------------------------------------------------------------

#[test]
fn spellings_of_the_same_sql_collapse() {
    assert_same(&[
        "total >= 0",
        "TOTAL>=0",
        "  total  >=\n\t0 ",
        "(total >= 0)",
        "((total >= 0))",
        "( ( total>=0 ) )",
        "total /* c */ >= 0",
        "total >= 0 -- trailing comment",
        "total >= -- c\n 0",
        "\"total\" >= 0",
        "total>=/* a /* nested */ b */0",
        "\r\ntotal\r\n>=\r\n0\r\n",
    ]);
    assert_same(&[
        "status in ('a', 'b')",
        "STATUS IN('a','b')",
        "status in ( 'a' , 'b' )",
        "\"status\" IN ('a' ,'b')",
    ]);
    assert_same(&["now()", "NOW( )", "now ()", "Now()", "\"now\"()"]);
    assert_same(&["x::text", "x :: TEXT", "X::\"text\""]);
    assert_same(&["a <> b", "a<>b", "A  <>  B"]);
    assert_same(&["array[1, 2]", "ARRAY [ 1 , 2 ]", "Array[1,2]"]);
    assert_same(&["t.col = 1", "T . COL = 1", "\"t\".\"col\" = 1"]);
    assert_same(&["1e5 + 1.5e-3", "1E5 + 1.5E-3", "1e5+1.5E-3"]);
    assert_same(&[
        "coalesce(a, 0) + 1",
        "COALESCE( a,0 )+1",
        "coalesce(a,/* zero */0) + 1",
    ]);
    assert_same(&["data ->> 'k' = 'V'", "DATA->>'k'='V'"]);
    assert_same(&[
        "case when a > 0 then 'Y' else 'n' end",
        "CASE WHEN a>0 THEN 'Y' ELSE 'n' END",
    ]);
    assert_same(&["\"name\" = 'x'", "name = 'x'", "NAME='x'"]);
    assert_same(&[
        "deleted_at is null",
        "(DELETED_AT IS NULL)",
        "deleted_at\nIS\nNULL",
    ]);
}

#[test]
fn documented_canonical_spelling() {
    assert_eq!(
        norm("((Total_Cents >= 0 AND  \"status\" IN ('a', 'B')))"),
        "total_cents >= 0 and status in('a', 'B')"
    );
    assert_eq!(norm("NOW( )"), "now()");
    assert_eq!(norm("ARRAY [ 1 ]"), "array[1]");
    assert_eq!(norm("x :: TEXT [ ]"), "x::text[]");
    assert_eq!(norm("\"status\" = 'x'"), "status = 'x'");
    assert_eq!(norm("\"Total\" > 0"), "\"Total\" > 0");
    assert_eq!(norm("(a) + (b)"), "(a) + (b)", "inner parentheses are kept");
    assert_eq!(norm("1E5"), "1e5", "numbers are lowercased");
}

#[test]
fn equivalent_spellings_give_byte_identical_snapshots() {
    let a = one(table().check(Check::new("c", "(A>=0)")).index(
        Index::new("i", [IndexColumn::expression("LOWER( a::TEXT )")])
            .where_clause("A IS NOT NULL"),
    ))
    .unwrap()
    .to_json()
    .unwrap();
    let b = one(table().check(Check::new("c", "a >= 0")).index(
        Index::new("i", [IndexColumn::expression("lower(a::text)")])
            .where_clause("(a is not null)"),
    ))
    .unwrap()
    .to_json()
    .unwrap();
    assert_eq!(a, b);
    let g = |sql: &str| {
        one(Table::new(ObjectName::public("t"))
            .column(Column::new("c", SqlType::Integer).generated_always_as(sql)))
        .unwrap()
        .model
        .tables[0]
            .columns[0]
            .generated
            .clone()
    };
    assert_eq!(g("A * 2"), g("(a*2)"));
}

// ---- what must NOT collapse ------------------------------------------------------------------------------------

#[test]
fn string_literals_are_untouched() {
    for s in [
        "'a  b'",
        "'A'",
        "'-- x'",
        "'/* */'",
        "'/* unterminated'",
        "'x -- y\n z'",
        "'It''s'",
        "''''",
        "'C:\\path\\'",
        "'é e\u{301} 😀 שלום \u{202E}'",
        "'\t\r\n'",
        "'(x)'",
        "' \"Q\" '",
        "E'a\\'b  C'",
        "E'\\\\'",
        "E'it''s -- no'",
        "$$ keep  THIS -- and /* this */ $$",
        "$tag$ A $$ b $tag$",
        "$a$ $b$ x $b$ $a$",
        "$_1$ CASE $_1$",
    ] {
        let n = norm(&format!("x = {s}"));
        assert_eq!(n, format!("x = {s}"), "string literal changed: {s:?}");
        assert_eq!(norm(&n), n);
    }
    // what follows a tricky literal is still lexed correctly
    assert_eq!(
        norm("'a\\' = 'B  C'"),
        "'a\\' = 'B  C'",
        "standard strings: backslash is not an escape"
    );
    assert_eq!(norm("E'\\\\' || 'X  Y'"), "E'\\\\' || 'X  Y'");
    assert_eq!(norm("$$a$$ || 'B  B' -- c"), "$$a$$ || 'B  B'");
    assert_eq!(norm("'--' || X"), "'--' || x");
    assert_eq!(norm("'/*' || X || '*/'"), "'/*' || x || '*/'");
}

#[test]
fn pairs_that_differ_in_meaning_stay_different() {
    for (a, b) in [
        ("x = 'a b'", "x = 'a  b'"),
        ("x = 'A'", "x = 'a'"),
        ("x = '-- y'", "x = ''"),
        ("x = '/* */'", "x = ''"),
        ("\"Total\" > 0", "total > 0"),
        ("\"TOTAL\" > 0", "total > 0"),
        ("\"two words\" > 0", "two_words > 0"),
        ("\"user\" = 'x'", "user = 'x'"),
        ("\"current_date\" > 0", "current_date > 0"),
        ("\"select\" > 0", "select > 0"),
        ("\"between\" > 0", "between > 0"),
        ("\"left\"(x)", "left(x)"),
        ("\"Ü\" > 0", "ü > 0"),
        ("1.0", "1.00"),
        ("1e5", "100000"),
        ("$$a$$", "$$A$$"),
        ("E'\\n'", "'\\n'"),
        ("a - -1", "a - 1"),
        ("x = 1 -- y", "x = 1 - y"),
    ] {
        assert_distinct(a, b);
    }
    for kept in [
        "\"Total\"",
        "\"two words\"",
        "\"user\"",
        "\"select\"",
        "\"current_date\"",
        "\"1abc\"",
        "\"a\"\"b\"",
        "\"ÜBER\"",
        "\"AND\"",
        "\"\u{202E}x\"",
    ] {
        assert!(
            norm(&format!("{kept} IS NULL")).starts_with(kept),
            "{kept} must keep its quotes"
        );
    }
}

#[test]
fn comments_are_never_created_by_respacing() {
    for sql in [
        "a - -1",
        "a-/**/-1",
        "a - - - 1",
        "a/ *b",
        "a * /b",
        "1 - -a",
        "a-/* x */-/* y */-1",
    ] {
        let n = norm(sql);
        assert!(
            !n.contains("--") && !n.contains("/*"),
            "{sql:?} -> {n:?} now contains a comment"
        );
    }
}

#[test]
fn prefixed_string_literals_keep_their_prefix_attached_and_uppercased() {
    // B'..', X'..', N'..', E'..', U&'..' are one token; the prefix is uppercased, the contents are untouched
    for (sql, expected) in [
        ("x = B'0101'", "x = B'0101'"),
        ("x = b'0101'", "x = B'0101'"),
        ("x = X'1F'", "x = X'1F'"),
        ("x = x'1f'", "x = X'1f'"),
        ("x = N'abc'", "x = N'abc'"),
        ("x = n'AbC  d'", "x = N'AbC  d'"),
        ("x = U&'d\\0061t'", "x = U&'d\\0061t'"),
        ("x = u&'d\\0061T'", "x = U&'d\\0061T'"),
        ("x = e'it\\'s  A'", "x = E'it\\'s  A'"),
        ("x = E'it\\'s  A'", "x = E'it\\'s  A'"),
        ("x = e'-- no' || e'/* no */'", "x = E'-- no' || E'/* no */'"),
    ] {
        let n = norm(sql);
        assert_eq!(n, expected, "{sql:?}");
        assert_eq!(norm(&n), n, "not idempotent: {n:?}");
    }
    // a word that merely ends in one of the letters is not a prefix
    assert_eq!(norm("date'2024-02-29'"), "date '2024-02-29'");
    assert_eq!(norm("typename'x'"), "typename 'x'");
    assert_ne!(norm("x = b'01'"), norm("x = '01'"));
}

#[test]
fn adjacent_string_literals_split_by_a_newline_stay_one_literal() {
    // PostgreSQL: 'foo' NEWLINE 'bar' is the single literal 'foobar'; 'foo' 'bar' on one line is a syntax error
    let n = norm("x = 'foo'\n'bar'");
    known_failure("sqlnorm.string_continuation_joined", || {
        assert!(n == "x = 'foo'\n'bar'" || n == "x = 'foobar'", "{n:?}");
    });
}

#[test]
fn a_row_constructor_keeps_its_parentheses() {
    // `DEFAULT (1, 2)` is a row; `DEFAULT 1, 2` does not parse. The outer pair is only redundant around one expression.
    let d = default_of(Column::new("c", SqlType::Custom("pair".into())).default_sql("(1, 2)"));
    known_failure("sqlnorm.row_constructor_unwrapped", || {
        assert_eq!(d, "(1, 2)");
    });
    assert_eq!(norm("(a, b) = (1, 2)"), "(a, b) = (1, 2)");
}

#[test]
fn whitespace_around_a_unary_minus_after_an_operator_does_not_matter() {
    // `a=-1` and `a = -1` are the same SQL (PostgreSQL drops a trailing `-` from `=-`); only whitespace differs
    let pairs = [("a=-1", "a = -1"), ("a<-1", "a < -1"), ("a>=-1", "a >= -1")];
    known_failure("sqlnorm.operator_minus_glued", || {
        for (a, b) in pairs {
            assert_eq!(norm(a), norm(b), "{a:?} vs {b:?}");
        }
    });
}

#[test]
fn quoted_identifiers_lose_only_unneeded_quotes() {
    assert_eq!(norm("\"status\" = 1"), "status = 1");
    assert_eq!(norm("\"a_1\" = 1"), "a_1 = 1");
    assert_eq!(norm("\"_x\" = 1"), "_x = 1");
    assert_eq!(norm("\"a\"\"b\" = 1"), "\"a\"\"b\" = 1");
    assert_eq!(norm("\"MyType\"(x)"), "\"MyType\"(x)");
    assert_eq!(norm("x::\"MyType\""), "x::\"MyType\"");
    assert_eq!(norm("\"s\".\"T\""), "s.\"T\"");
    assert_eq!(
        norm("É = é"),
        "É = é",
        "PostgreSQL does not fold non-ASCII letters in UTF-8"
    );
}

#[test]
fn other_tokens_are_kept() {
    assert_eq!(norm("$1 + $2"), "$1 + $2");
    assert_eq!(norm("a$b = 1"), "a$b = 1");
    assert_eq!(
        norm("data @> '{\"k\": 1}'::JSONB"),
        "data @> '{\"k\": 1}'::jsonb"
    );
    assert_eq!(norm("v <-> '[1,2]'"), "v <-> '[1,2]'");
    assert_eq!(norm("name ~~* 'A%'"), "name ~~* 'A%'");
    assert_eq!(norm("x != 1"), "x != 1");
    assert_eq!(norm("a[1:2]"), norm("a[1 : 2]"));
    assert_eq!(norm("INTERVAL '1 Day'"), "interval '1 Day'");
    assert_eq!(norm(".5 + 0.5"), ".5 + 0.5");
}

#[test]
fn unterminated_sql_is_an_error_naming_the_json_path() {
    for bad in [
        "'abc",
        "\"abc",
        "/* abc",
        "/* /* nested */",
        "$$abc",
        "$x$ abc $y$",
        "E'abc\\'",
        "x = 'it''s",
    ] {
        let e = one(table().check(Check::new("c", bad))).unwrap_err();
        assert!(matches!(e.kind, K::InvalidSql(_)), "{bad:?}: {e:?}");
        assert_eq!(
            e.json_path.as_deref(),
            Some("schema.tables[0].checks[0].expression"),
            "{bad:?}"
        );
        assert!(e.file.is_none());
    }
    let path = |t: Table| one(t).unwrap_err().json_path.unwrap();
    let col = |c: Column| Table::new(ObjectName::public("t")).column(c);
    assert_eq!(
        path(col(Column::new("a", SqlType::Text).default_sql("'x"))),
        "schema.tables[0].columns[0].default.sql"
    );
    assert_eq!(
        path(col(
            Column::new("a", SqlType::Text).generated_always_as("'x")
        )),
        "schema.tables[0].columns[0].generated"
    );
    assert_eq!(
        path(table().index(Index::new("i", [IndexColumn::column("a")]).where_clause("'x"))),
        "schema.tables[0].indexes[0].where"
    );
    // the path is the one in the written file: tables and checks are sorted there
    let two = Model::new()
        .with_table(
            Table::new(ObjectName::public("b"))
                .check(Check::new("z", "1"))
                .check(Check::new("a", "'x")),
        )
        .with_table(Table::new(ObjectName::public("a")));
    let e = Snapshot::new(&two, None).unwrap_err();
    assert_eq!(
        e.json_path.as_deref(),
        Some("schema.tables[1].checks[0].expression")
    );
}

#[test]
fn index_expression_error_path_matches_the_file() {
    // the file spells an expression key as `columns[k].key.expression` ({"key": {"expression": ".."}})
    let e = one(table().index(Index::new(
        "i",
        [
            IndexColumn::column("a"),
            IndexColumn::expression("lower('x)"),
        ],
    )))
    .unwrap_err();
    known_failure("sqlnorm.index_expression_error_path", || {
        assert_eq!(
            e.json_path.as_deref(),
            Some("schema.tables[0].indexes[0].columns[1].key.expression")
        );
    });
}

#[test]
fn hostile_expressions_do_not_hang_or_panic() {
    let big_string = format!("x = '{}'", "a''b ".repeat(200_000));
    for sql in [
        String::new(),
        " ".repeat(100_000),
        "(".repeat(10_000),
        ")".repeat(10_000),
        "/*".repeat(50_000),
        format!("{}{}", "/*".repeat(50_000), "*/".repeat(50_000)),
        "$".repeat(10_000),
        "$a".repeat(10_000),
        "'".repeat(10_001),
        "--".repeat(50_000),
        "\u{0}\u{FEFF}\u{200B}".repeat(1_000),
        big_string,
        "e'".repeat(10_000),
        "::".repeat(10_000),
    ] {
        let _ = one(table().check(Check::new("c", sql)));
    }
}

#[test]
fn deeply_wrapped_expressions_normalize_in_linear_time() {
    // stripping one outer pair at a time re-scans the whole expression: quadratic in the nesting depth
    let depth = 50_000;
    let sql = format!("{}a > 0{}", "(".repeat(depth), ")".repeat(depth));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = one(table().check(Check::new("c", sql)))
            .map(|s| s.model.tables[0].checks[0].expression.clone());
        let _ = tx.send(r);
    });
    let got = rx.recv_timeout(Duration::from_secs(3));
    known_failure("sqlnorm.nested_parens_quadratic", || {
        assert_eq!(got.expect("still normalizing after 3 s").unwrap(), "a > 0");
    });
}

// ---- literal defaults ------------------------------------------------------------------------------------------

#[test]
fn typed_literals_and_their_sql_spelling_give_identical_snapshots() {
    let a = schema! {
        table t {
            n: integer().default(0),
            m: bigint().default(-5),
            b: boolean().default(true),
            s: text().default("it's"),
            d: numeric(10, 2).default(1.50),
        }
    };
    let b = schema! {
        table t {
            n: integer().default_sql("0"),
            m: bigint().default_sql("-5"),
            b: boolean().default_sql("TRUE"),
            s: text().default_sql("'it''s'"),
            d: numeric(10, 2).default_sql("1.50"),
        }
    };
    let c = schema! {
        table t {
            n: integer().default_sql(" 0 "),
            m: bigint().default_sql("( - 5 )"),
            b: boolean().default_sql("true"),
            s: text().default_sql(" ( 'it''s' ) "),
            d: numeric(10, 2).default_sql("(1.50)"),
        }
    };
    let j = |m: &Model| Snapshot::new(m, None).unwrap().to_json().unwrap();
    assert_eq!(j(&a), j(&b));
    assert_eq!(j(&a), j(&c));
}

#[test]
fn literal_text_is_quoted_and_escaped() {
    let t = |s: &str| lit(Literal::Text(s.into()));
    assert_eq!(t("draft"), "'draft'");
    assert_eq!(t(""), "''");
    assert_eq!(t("it's"), "'it''s'");
    assert_eq!(t("'"), "''''");
    assert_eq!(t("''"), "''''''");
    assert_eq!(t("\\"), "'\\'");
    assert_eq!(t("\\'"), "'\\'''");
    assert_eq!(t("C:\\path\\"), "'C:\\path\\'");
    assert_eq!(t("-- x"), "'-- x'");
    assert_eq!(t("/* x"), "'/* x'");
    assert_eq!(t("$$"), "'$$'");
    assert_eq!(t("a\nb\tc\r"), "'a\nb\tc\r'");
    assert_eq!(t("  Spaces  CASE "), "'  Spaces  CASE '");
    assert_eq!(
        t("😀 e\u{301} שלום \u{202E}"),
        "'😀 e\u{301} שלום \u{202E}'"
    );
    assert_eq!(t("E'x'"), "'E''x'''");
    // literal text and the same text as SQL are one snapshot; a number and its text are not
    assert_eq!(t("0"), "'0'");
    assert_ne!(t("0"), lit(Literal::Int(0)));
    assert_ne!(t("true"), lit(Literal::Bool(true)));
    assert_ne!(lit(Literal::Number("1.0".into())), lit(Literal::Int(1)));
}

#[test]
fn literal_numbers_and_bools_are_plain_sql() {
    assert_eq!(lit(Literal::Int(0)), "0");
    assert_eq!(lit(Literal::Int(i64::MAX)), "9223372036854775807");
    assert_eq!(lit(Literal::Bool(true)), "true");
    assert_eq!(lit(Literal::Bool(false)), "false");
    assert_eq!(lit(Literal::Number("1.5E3".into())), "1.5e3");
    // a negative literal and its SQL spelling are the same snapshot, however the minus is spaced
    assert_eq!(
        lit(Literal::Int(-5)),
        default_of(Column::new("c", SqlType::Text).default_sql("-5"))
    );
    assert_eq!(
        lit(Literal::Int(i64::MIN)),
        default_of(Column::new("c", SqlType::Text).default_sql("-9223372036854775808"))
    );
}

#[test]
fn nan_and_infinity_literals_are_quoted() {
    assert_eq!(lit(Literal::Number("NaN".into())), "'NaN'");
    assert_eq!(lit(Literal::Number("Infinity".into())), "'Infinity'");
    assert_eq!(lit(Literal::Number("-Infinity".into())), "'-Infinity'");
}

#[test]
fn text_literal_with_nul_is_rejected_when_the_snapshot_is_created() {
    for text in ["\u{0}", "a\u{0}b", "tail\u{0}"] {
        let e = one(Table::new(ObjectName::public("t"))
            .column(Column::new("c", SqlType::Text).default_literal(text)))
        .unwrap_err();
        assert!(matches!(e.kind, K::InvalidSql(_)), "{text:?}: {e:?}");
        // contract question: `default` (the literal) or `default.sql` (where it would be written); either names it
        let at = e.json_path.as_deref().unwrap_or_default();
        assert!(
            at.starts_with("schema.tables[0].columns[0].default"),
            "{at}"
        );
    }
}

#[test]
fn unusual_literals_do_not_panic() {
    for l in [
        Literal::Number("nan".into()),
        Literal::Number("-0.0".into()),
        Literal::Number(String::new()),
        Literal::Text("\u{FEFF}\u{200B}".into()),
    ] {
        let _ = one(Table::new(ObjectName::public("t"))
            .column(Column::new("c", SqlType::Text).default_literal(l)));
    }
}

// ---- PostgreSQL 15: the SQL means the same value ---------------------------------------------------------------

fn container() -> Option<String> {
    let c = std::env::var("DIESEL_KIT_PG_CONTAINER")
        .ok()
        .filter(|c| !c.is_empty());
    if c.is_none() {
        eprintln!(
            "skipped: set DIESEL_KIT_PG_CONTAINER to a running postgres:15 container to check against PostgreSQL"
        );
    }
    c
}

/// Runs `sql` in a rolled-back transaction; the rows of the last statement, or the error.
fn psql(container: &str, sql: &str) -> Result<String, String> {
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            container,
            "psql",
            "-U",
            "postgres",
            "-X",
            "-q",
            "-A",
            "-t",
            "-v",
            "ON_ERROR_STOP=1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("BEGIN;\n{sql}\nROLLBACK;\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim_end().to_owned())
    }
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn pg_literal_defaults_store_the_literal_value() {
    let Some(c) = container() else { return };
    let text = |s: &str| {
        (
            Literal::Text(s.into()),
            "text",
            format!("convert_from(decode('{}', 'hex'), 'UTF8')", hex(s)),
        )
    };
    let cases = [
        text("draft"),
        text(""),
        text("it's"),
        text("'"),
        text("''"),
        text("\\"),
        text("\\'"),
        text("C:\\path\\"),
        text("-- x"),
        text("/* x"),
        text("$$"),
        text("E'x'"),
        text("a\nb\tc\r\n"),
        text("  Spaces  CASE "),
        text("😀 e\u{301} שלום \u{202E}"),
        (Literal::Int(0), "integer", "0".to_owned()),
        (Literal::Int(-5), "integer", "'-5'::int".to_owned()),
        (
            Literal::Int(i64::MIN),
            "bigint",
            "'-9223372036854775808'::bigint".to_owned(),
        ),
        (
            Literal::Int(i64::MAX),
            "bigint",
            "'9223372036854775807'::bigint".to_owned(),
        ),
        (Literal::Bool(true), "boolean", "'t'::boolean".to_owned()),
        (Literal::Bool(false), "boolean", "'f'::boolean".to_owned()),
        (
            Literal::Number("1.50".into()),
            "numeric(10,2)",
            "'1.50'::numeric".to_owned(),
        ),
        (
            Literal::Number("1e10".into()),
            "double precision",
            "'1e10'::float8".to_owned(),
        ),
        (
            Literal::Number("-1.5e-3".into()),
            "double precision",
            "'-0.0015'::float8".to_owned(),
        ),
        (
            Literal::Number("123456789012345678901234567890.123".into()),
            "numeric",
            "'123456789012345678901234567890.123'::numeric".to_owned(),
        ),
    ];
    let mut wrong = Vec::new();
    for (l, ty, expected) in cases {
        let sql = default_of(Column::new("c", SqlType::Text).default_literal(l.clone()));
        let r = psql(
            &c,
            &format!(
                "CREATE TABLE t (c {ty} DEFAULT {sql});\nINSERT INTO t DEFAULT VALUES;\nSELECT (c IS NOT DISTINCT FROM {expected})::text FROM t;"
            ),
        );
        if r.as_deref() != Ok("true") {
            wrong.push(format!("{l:?} as {sql:?}: {r:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Evaluates an expression as written and as normalized; they must give the same result (or both fail).
fn pg_same(c: &str, setup: &str, expr: &str, normalized: &str) -> Result<(), String> {
    let run = |e: &str| {
        psql(
            c,
            &format!(
                "{setup}\nSELECT {e} FROM (VALUES (1, 'X', 2, -3)) AS v(\"user\", status, a, b);"
            ),
        )
    };
    let (orig, norm) = (run(expr), run(normalized));
    match (&orig, &norm) {
        (Ok(a), Ok(b)) if a == b => Ok(()),
        (Err(_), Err(_)) => Ok(()),
        _ => Err(format!("{expr:?} -> {normalized:?}: {orig:?} vs {norm:?}")),
    }
}

#[test]
fn pg_normalization_keeps_the_meaning_of_expressions() {
    let Some(c) = container() else { return };
    let mut wrong = Vec::new();
    for expr in [
        "'-- x' || '/* */'",
        "'a  B' || E'\\n' || e'it\\'s'",
        "$$ x -- y $$ || $t$ a $$ b $t$",
        "'C:\\path\\'",
        "\"user\" + a",
        "status = 'X' AND \"status\" <> 'x'",
        "a - -1",
        "a-/**/-1",
        "- - a",
        "a<>b",
        "a!=b",
        "a=-1",
        "b<-1",
        "a>=-1",
        "((a)) + (b)",
        "array[1,2][1]",
        "'{1,2}'::int[]",
        "1.5E3 + .5 + 1e-3",
        "/* a /* b */ c */ 1",
        "'é' || 'Ü' || upper('é')",
        "CASE WHEN a > 0 THEN 'Y' ELSE 'n' END",
        "coalesce(NULL, 'X')",
        "interval '1 day' + date '2024-02-29'",
        "timestamptz '2024-12-31 23:59:59+00' AT TIME ZONE 'UTC'",
        "1 between 0 and 2 and not(false) and exists(select 1)",
        "ROW(1, 2)",
        "a IN (1, 2)",
        "b'0101' || B'1'",
        "x'1f'",
        "n'AbC'",
        "u&'d\\0061T'",
        "e'a\\nb' || E'\\x41'",
        "'foo'\n  'bar'  \n'baz'",
        "(1, 2)",
        "((1, 'x'))",
    ] {
        if let Err(e) = pg_same(&c, "", expr, &norm(expr)) {
            wrong.push(e);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // the red findings above, confirmed on PostgreSQL
    for (expr, id) in [
        ("B'0101'", "pg.bit_string_prefix_split"),
        ("X'1F'", "pg.hex_string_prefix_split"),
        ("N'abc'", "pg.national_string_prefix_split"),
        ("U&'d\\0061t'", "pg.unicode_string_prefix_split"),
        ("'foo'\n'bar'", "pg.string_continuation_joined"),
    ] {
        let r = pg_same(&c, "", expr, &norm(expr));
        known_failure(id, || r.clone().unwrap());
    }
    let row = default_of(Column::new("c", SqlType::Custom("pair".into())).default_sql("(1, 2)"));
    let ddl = |d: &str| {
        psql(
            &c,
            &format!(
                "CREATE TYPE pair AS (x int, y int);\nCREATE TABLE t (c pair DEFAULT {d});\nINSERT INTO t DEFAULT VALUES;\nSELECT c::text FROM t;"
            ),
        )
    };
    let (orig, normalized) = (ddl("(1, 2)"), ddl(&row));
    assert_eq!(orig.as_deref(), Ok("(1,2)"));
    known_failure("pg.row_constructor_unwrapped", || {
        assert_eq!(normalized, orig)
    });
}
