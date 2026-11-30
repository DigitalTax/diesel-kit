//! Hostile and large inputs: unicode and keyword names, deep dependency chains, declaration order, generated garbage,
//! PostgreSQL limits, and the size of a big schema.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;
use std::time::Instant;

use common::known_failure;
use diesel_kit::model::{
    Check, Column, Enum, ForeignKey, Index, IndexColumn, Model, ObjectName, PrimaryKey, Sequence,
    SqlObject, SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::{ValidationErrorKind as K, schema};

fn public(name: &str) -> ObjectName {
    ObjectName::public(name)
}

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

// ---- names -------------------------------------------------------------------------------------------------------

#[test]
fn unicode_names_compile_and_validate() {
    let model = schema! {
        enum estado { "borrador", "emitida", "✓ pagada", "مدفوعة" }
        table facturación {
            año: integer().primary_key(),
            señal: estado().not_null().default("✓ pagada"),
            "🚀 launch": text(),
            "e\u{301}": text(),
            "שלום": text(),
            "名前": text().unique(),
            index("idx_名前", ["名前", sql("lower(\"שלום\")")]),
        }
        table líneas {
            id: integer().primary_key(),
            factura_año: integer().not_null().references(facturación.año).on_delete(cascade),
        }
    };
    assert_eq!(model.validate(), Ok(()));
    let t = &model.tables[0];
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["año", "señal", "🚀 launch", "e\u{301}", "שלום", "名前"]
    );
    assert_eq!(t.uniques[0].name, "facturación_名前_key");
    assert_eq!(
        model.tables[1].foreign_keys[0].name,
        "líneas_factura_año_fkey"
    );
    assert_eq!(model.enums[0].values[3], "مدفوعة");
}

#[test]
fn rust_keywords_and_sql_reserved_words_are_names() {
    let model = schema! {
        enum table { "a" }
        enum r#type { "b" }
        table r#enum {
            r#match: integer().primary_key(),
            r#fn: table().not_null(),
            r#async: r#type(),
            self: text(),
            Self: text(),
            crate: text(),
            super: text(),
            index: integer(),
            check: text(),
            unique: text(),
            primary_key: text(),
        }
        table user {
            select: integer().primary_key(),
            order: integer().references(r#enum.r#match),
            from: text(),
            group: text(),
            "where": text(),
            r#struct: integer(),
            unique([from, group]),
            index("user_order_idx", [order, "where"]),
        }
        raw r#trait { create = "SELECT 1", depends_on = [user, r#enum, table] }
    };
    assert_eq!(model.validate(), Ok(()));
    let t = &model.tables[0];
    assert_eq!(t.name, public("enum"));
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "match",
            "fn",
            "async",
            "self",
            "Self",
            "crate",
            "super",
            "index",
            "check",
            "unique",
            "primary_key"
        ]
    );
    assert_eq!(t.columns[1].ty, SqlType::Enum(public("table")));
    assert_eq!(t.columns[2].ty, SqlType::Enum(public("type")));
    let user = &model.tables[1];
    assert_eq!(user.foreign_keys[0].references, public("enum"));
    assert_eq!(user.uniques[0].name, "user_from_group_key");
    assert_eq!(model.objects[0].name, public("trait"));
}

#[test]
fn hostile_strings_are_carried_verbatim() {
    let huge = "x".repeat(1 << 20);
    let model = Model::new().with_table(
        Table::new(public("t"))
            .column(Column::new(
                "a\"b",
                SqlType::Custom("\"; DROP TABLE x; --".into()),
            ))
            .column(Column::new("c\\d", SqlType::Text).default_literal("it's \"quoted\" \\ \u{0}"))
            .column(Column::new("big", SqlType::Text).default_sql(huge.clone()))
            .check(Check::new(" ", "a IS NOT NULL")),
    );
    assert_eq!(model.validate(), Ok(()));
    assert_eq!(
        model.tables[0].columns[2].default,
        Some(diesel_kit::model::DefaultValue::Sql(huge))
    );
    assert_eq!(
        model.tables[0].columns[0].ty.to_string(),
        "\"; DROP TABLE x; --"
    );
}

// ---- dependency chains --------------------------------------------------------------------------------------------

fn chain(n: usize, cyclic: bool) -> Model {
    let mut m = Model::new();
    for i in 0..n {
        let dep = if i + 1 < n {
            Some(format!("o{}", i + 1))
        } else if cyclic {
            Some("o0".to_owned())
        } else {
            None
        };
        m = m.with_object(
            SqlObject::new(
                public(&format!("o{i}")),
                SqlObjectKind::Function,
                "SELECT 1",
            )
            .depends_on(dep.map(|d| public(&d))),
        );
    }
    m
}

#[test]
fn deep_dependency_chains_do_not_overflow_the_stack() {
    // A 2 MiB stack (a Tokio worker's) and a 5 000-object chain: recursion would overflow, the DFS must not.
    let out = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            let start = Instant::now();
            let ok = chain(5_000, false).validate();
            let cyclic = chain(5_000, true).validate().unwrap_err();
            (ok, cyclic, start.elapsed())
        })
        .unwrap()
        .join()
        .expect("validate crashed on a deep chain");
    assert_eq!(out.0, Ok(()));
    assert!(
        !out.1.is_empty() && out.1.iter().all(|e| e.kind == K::DependencyCycle),
        "{:?}",
        out.1
    );
    eprintln!("two 5k-object chains validated in {:?}", out.2);
}

#[test]
#[ignore = "measurement; run with --ignored --nocapture"]
fn measure_dependency_chain_scaling() {
    // Measured 2026-11-30 (x86_64 Linux, rustc 1.97): debug 5k = 0.14 s, 10k = 0.58 s, 20k = 2.2 s; release 27 ms,
    // 123 ms, 444 ms. Quadratic: every
    // `depends_on` entry scans all tables, enums, sequences and objects (validate.rs `object`).
    for n in [5_000, 10_000, 20_000] {
        let m = chain(n, false);
        let start = Instant::now();
        assert_eq!(m.validate(), Ok(()));
        eprintln!("{n} objects: {:?}", start.elapsed());
    }
}

// ---- declaration order ----------------------------------------------------------------------------------------

/// The items of a small schema with problems in several places, as separate pieces to shuffle.
enum Piece {
    Schema(&'static str),
    Enum(Enum),
    Sequence(Sequence),
    Table(Table),
    Object(SqlObject),
}

fn pieces() -> Vec<Piece> {
    let s = |n: &str| ObjectName::new("s", n);
    vec![
        Piece::Schema("s"),
        Piece::Enum(Enum::new(s("status"), ["a", "b"])),
        Piece::Sequence(Sequence::new(public("numbers"))),
        Piece::Table(
            Table::new(public("a"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .column(Column::new("b_id", SqlType::BigInt))
                .column(Column::new("st", SqlType::Enum(s("status"))))
                .primary_key(PrimaryKey::new(["id"]))
                .foreign_key(ForeignKey::new(["b_id"], s("b"), ["id"]))
                .index(Index::new("shared_idx", [IndexColumn::column("id")])),
        ),
        Piece::Table(
            Table::new(s("b"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .column(Column::new("a_id", SqlType::BigInt))
                .primary_key(PrimaryKey::new(["id"]))
                .foreign_key(ForeignKey::new(["a_id"], public("a"), ["id"])),
        ),
        // problems: an index name taken twice in `public`, an unknown enum, a cycle
        Piece::Table(
            Table::new(public("c"))
                .column(Column::new("x", SqlType::Enum(public("nope"))))
                .index(Index::new("shared_idx", [IndexColumn::column("x")])),
        ),
        Piece::Object(
            SqlObject::new(public("f"), SqlObjectKind::Function, "x").depends_on([public("g")]),
        ),
        Piece::Object(
            SqlObject::new(public("g"), SqlObjectKind::Function, "x")
                .depends_on([public("f"), public("a")]),
        ),
        Piece::Object(
            SqlObject::new(public("h"), SqlObjectKind::Trigger, "x")
                .depends_on([s("b"), public("numbers")]),
        ),
    ]
}

fn assemble(order: &[usize]) -> Model {
    let mut items: Vec<Option<Piece>> = pieces().into_iter().map(Some).collect();
    let mut m = Model::new();
    for &i in order {
        m = match items[i].take().unwrap() {
            Piece::Schema(n) => m.with_schema(n),
            Piece::Enum(e) => m.with_enum(e),
            Piece::Sequence(q) => m.with_sequence(q),
            Piece::Table(t) => m.with_table(t),
            Piece::Object(o) => m.with_object(o),
        };
    }
    m
}

fn kind_counts(m: &Model) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for e in m.validate().err().unwrap_or_default() {
        *out.entry(format!("{:?}", e.kind)).or_insert(0) += 1;
    }
    out
}

#[test]
fn validation_does_not_depend_on_declaration_order() {
    let n = pieces().len();
    let reference = kind_counts(&assemble(&(0..n).collect::<Vec<_>>()));
    assert_eq!(
        reference.keys().map(String::as_str).collect::<Vec<_>>(),
        ["DependencyCycle", "DuplicateName", "UnknownEnum"]
    );
    let mut rng = Rng(0x00C0_FFEE);
    for _ in 0..200 {
        let mut order: Vec<usize> = (0..n).collect();
        rng.shuffle(&mut order);
        let m = assemble(&order);
        assert_eq!(kind_counts(&m), reference, "order {order:?}");
        // and the same model always yields the same list
        assert_eq!(m.validate(), m.clone().validate());
    }
}

#[test]
fn macro_output_does_not_depend_on_declaration_order_beyond_item_order() {
    let forward = schema! {
        enum st { "a" }
        columns stamps { created_at: timestamptz().not_null().default_sql("now()") }
        table parent { id: integer().primary_key(), ..stamps }
        table child { id: integer().primary_key(), parent_id: integer().references(parent.id), s: st() }
    };
    let backward = schema! {
        table child { id: integer().primary_key(), parent_id: integer().references(parent.id), s: st() }
        table parent { id: integer().primary_key(), ..stamps }
        columns stamps { created_at: timestamptz().not_null().default_sql("now()") }
        enum st { "a" }
    };
    assert_eq!(forward.validate(), Ok(()));
    assert_eq!(backward.validate(), Ok(()));
    let sorted = |m: &Model| {
        let mut t = m.tables.clone();
        t.sort_by(|a, b| a.name.cmp(&b.name));
        (t, m.enums.clone())
    };
    assert_eq!(sorted(&forward), sorted(&backward));
}

// ---- generated garbage ----------------------------------------------------------------------------------------------

fn garbage_name(rng: &mut Rng) -> String {
    let pool = [
        "",
        " ",
        "id",
        "a",
        "b",
        "ñ",
        "🦀",
        "e\u{301}",
        "\u{202e}rtl",
        "\0",
        "Users",
        "users",
        "select",
        "public",
        "__proto__",
        "constructor",
        "x".repeat(63).leak(),
        "x".repeat(64).leak(),
        "ñ".repeat(32).leak(),
    ];
    let mut s = (*rng.pick(&pool)).to_owned();
    if rng.below(3) == 0 {
        s.push_str(rng.pick(&pool));
    }
    s
}

fn garbage_type(rng: &mut Rng, depth: usize) -> SqlType {
    let n = |r: &mut Rng| {
        [
            None,
            Some(0),
            Some(1),
            Some(6),
            Some(7),
            Some(1000),
            Some(1001),
            Some(u32::MAX),
        ][r.below(8)]
    };
    // Scales inside and outside PostgreSQL's -1000..=1000, negatives included.
    let scale = |r: &mut Rng| {
        [
            None,
            Some(0),
            Some(-1),
            Some(-2),
            Some(1000),
            Some(1001),
            Some(-1000),
            Some(-1001),
            Some(i32::MAX),
            Some(i32::MIN),
        ][r.below(10)]
    };
    match rng.below(10) {
        0 => SqlType::Numeric {
            precision: n(rng),
            scale: scale(rng),
        },
        1 => SqlType::Varchar(n(rng)),
        2 => SqlType::Char(n(rng)),
        3 => SqlType::Timestamp {
            precision: n(rng),
            with_time_zone: rng.below(2) == 0,
        },
        4 => SqlType::Interval { precision: n(rng) },
        5 => SqlType::Enum(public(&garbage_name(rng))),
        6 => SqlType::Custom(garbage_name(rng)),
        7 if depth < 4 => garbage_type(rng, depth + 1).array(),
        8 => SqlType::Integer,
        _ => SqlType::Text,
    }
}

fn garbage_model(rng: &mut Rng) -> Model {
    let mut m = Model::new();
    for _ in 0..rng.below(3) {
        m = m.with_schema(garbage_name(rng));
    }
    for _ in 0..rng.below(3) {
        let labels: Vec<String> = (0..rng.below(4)).map(|_| garbage_name(rng)).collect();
        m = m.with_enum(Enum::new(public(&garbage_name(rng)), labels));
    }
    let tables: Vec<String> = (0..rng.below(5)).map(|_| garbage_name(rng)).collect();
    for name in &tables {
        let mut t = Table::new(ObjectName::new(garbage_name(rng), name.clone()));
        let cols: Vec<String> = (0..rng.below(5)).map(|_| garbage_name(rng)).collect();
        for c in &cols {
            let mut col = Column::new(c.clone(), garbage_type(rng, 0));
            if rng.below(2) == 0 {
                col = col.not_null();
            }
            if rng.below(4) == 0 {
                col = col.default_sql(garbage_name(rng));
            }
            t = t.column(col);
        }
        let some_cols =
            |r: &mut Rng| -> Vec<String> { (0..r.below(3)).map(|_| garbage_name(r)).collect() };
        if rng.below(2) == 0 {
            t = t.primary_key(PrimaryKey::new(some_cols(rng)));
        }
        if rng.below(2) == 0 {
            t = t.unique(Unique::new(some_cols(rng)));
        }
        if rng.below(2) == 0 {
            let target = public(rng.pick(&tables));
            t = t.foreign_key(ForeignKey::new(some_cols(rng), target, some_cols(rng)));
        }
        if rng.below(2) == 0 {
            let cols: Vec<IndexColumn> = some_cols(rng)
                .into_iter()
                .map(IndexColumn::column)
                .collect();
            t = t.index(Index::new(garbage_name(rng), cols).include(some_cols(rng)));
        }
        m = m.with_table(t);
    }
    for _ in 0..rng.below(4) {
        let deps: Vec<ObjectName> = (0..rng.below(3))
            .map(|_| public(&garbage_name(rng)))
            .collect();
        m = m.with_object(
            SqlObject::new(
                public(&garbage_name(rng)),
                SqlObjectKind::Other,
                garbage_name(rng),
            )
            .depends_on(deps),
        );
    }
    m
}

#[test]
fn generated_garbage_never_panics_and_always_explains_itself() {
    let mut rng = Rng(0xD1E5_E1C1_7000_0002);
    let mut rejected = 0;
    for i in 0..3_000 {
        let m = garbage_model(&mut rng);
        let first = std::panic::catch_unwind(|| m.validate())
            .unwrap_or_else(|_| panic!("validate panicked on #{i}: {m:#?}"));
        assert_eq!(first, m.validate(), "#{i} is not deterministic");
        if let Err(errs) = first {
            rejected += 1;
            assert_ne!(errs.len(), 0, "Err must carry at least one error");
            for e in errs {
                assert!(
                    !e.message.trim().is_empty() && !e.location.trim().is_empty(),
                    "#{i}: {e:?}"
                );
            }
        }
        for c in m.tables.iter().flat_map(|t| &t.columns) {
            let _ = c.ty.to_string();
        }
    }
    assert!(
        rejected > 2_000,
        "the generator should mostly produce invalid models ({rejected})"
    );
}

// ---- PostgreSQL limits ----------------------------------------------------------------------------------------------

#[test]
fn more_than_1600_columns_is_rejected() {
    // PostgreSQL: tables can have at most 1600 columns.
    known_failure("validate.limit.columns_per_table", || {
        let mut t = Table::new(public("wide"));
        for i in 0..1601 {
            t = t.column(Column::new(format!("c{i}"), SqlType::Integer));
        }
        assert!(Model::new().with_table(t).validate().is_err());
    });
}

#[test]
fn more_than_32_index_columns_is_rejected() {
    // PostgreSQL: cannot use more than 32 columns in an index (INDEX_MAX_KEYS).
    known_failure("validate.limit.index_columns", || {
        let mut t = Table::new(public("t"));
        for i in 0..33 {
            t = t.column(Column::new(format!("c{i}"), SqlType::Integer));
        }
        let cols: Vec<IndexColumn> = (0..33)
            .map(|i| IndexColumn::column(format!("c{i}")))
            .collect();
        let m = Model::new().with_table(t.index(Index::new("t_wide_idx", cols)));
        assert!(m.validate().is_err());
    });
}

// ---- big schemas ------------------------------------------------------------------------------------------------

/// `tables` tables of `columns` columns each, every table but the first with a foreign key to the previous one, a
/// unique constraint, an index and a check.
fn big_model(tables: usize, columns: usize) -> Model {
    let mut m = Model::new().with_enum(Enum::new(public("status"), ["a", "b", "c"]));
    for t in 0..tables {
        let mut table = Table::new(public(&format!("table_{t}")))
            .column(Column::new("id", SqlType::BigInt).not_null())
            .primary_key(PrimaryKey::new(["id"]));
        for c in 1..columns {
            let ty = match c % 4 {
                0 => SqlType::Text,
                1 => SqlType::BigInt,
                2 => SqlType::Enum(public("status")),
                _ => SqlType::Numeric {
                    precision: Some(18),
                    scale: Some(2),
                },
            };
            table = table.column(Column::new(format!("col_{c}"), ty));
        }
        table = table
            .unique(Unique::new(["col_1", "col_4"]))
            .index(Index::new(
                format!("table_{t}_idx"),
                [IndexColumn::column("col_2")],
            ))
            .check(Check::new(format!("table_{t}_chk"), "col_1 > 0"));
        if t > 0 {
            table = table.foreign_key(ForeignKey::new(
                ["col_1"],
                public(&format!("table_{}", t - 1)),
                ["id"],
            ));
        }
        m = m.with_table(table);
    }
    m
}

#[test]
fn big_model_validates() {
    let start = Instant::now();
    let m = big_model(500, 60);
    let built = start.elapsed();
    assert_eq!(m.validate(), Ok(()));
    eprintln!(
        "500 x 60 built in {built:?}, validated in {:?}",
        start.elapsed().saturating_sub(built)
    );
}

/// Writes a crate whose `main` is one `schema!` with `tables` x `columns`, builds it (debug profile) and runs it.
/// Returns the build time and the binary's output (or how it died).
fn compile_big_schema(tables: usize, columns: usize) -> (std::time::Duration, String) {
    use std::fmt::Write as _;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/big-schema");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let kit = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"big-schema\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n\
             [dependencies]\ndiesel-kit = {{ path = {:?} }}\n\n[workspace]\n",
            kit.display().to_string()
        ),
    )
    .unwrap();
    let mut code = String::from(
        "fn main() {\n    let model = diesel_kit::schema! {\n        enum status { \"a\", \"b\" }\n",
    );
    for t in 0..tables {
        let _ = writeln!(code, "        table table_{t} {{");
        code.push_str("            id: bigint().primary_key(),\n");
        for c in 1..columns {
            let ty = [
                "text()",
                "bigint().not_null().default(0)",
                "status()",
                "numeric(18, 2)",
            ][c % 4];
            let _ = writeln!(code, "            col_{c}: {ty},");
        }
        if t > 0 {
            let _ = writeln!(
                code,
                "            parent_id: bigint().references(table_{}.id).on_delete(cascade),",
                t - 1
            );
        }
        let _ = writeln!(
            code,
            "            index(\"table_{t}_idx\", [col_2]),\n        }}"
        );
    }
    code.push_str("    };\n    assert!(model.validate().is_ok());\n    println!(\"{}\", model.tables.len());\n}\n");
    std::fs::write(src.join("main.rs"), code).unwrap();
    // build the dependencies first so the time is the schema's own
    let build = |touch: bool| {
        if touch {
            std::fs::write(
                src.join("main.rs"),
                std::fs::read(src.join("main.rs")).unwrap(),
            )
            .unwrap();
        }
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--manifest-path"])
            .arg(root.join("Cargo.toml"))
            .status()
            .unwrap();
        assert!(status.success());
    };
    build(false);
    let start = Instant::now();
    build(true);
    let elapsed = start.elapsed();
    let out = std::process::Command::new(root.join("target/debug/big-schema"))
        .output()
        .unwrap();
    let ran = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    } else {
        String::from_utf8_lossy(&out.stderr).trim().to_owned()
    };
    (elapsed, ran)
}

#[test]
#[ignore = "measurement (about a minute); run with --ignored --nocapture"]
fn measure_compiling_a_500_table_schema() {
    // Measured 2026-11-30, x86_64 Linux, rustc 1.97, dependencies prebuilt, 500 tables x 60 columns (30 000 columns,
    // 499 foreign keys, 1.1 MB of source), `/usr/bin/time` on `cargo build` of the generated crate:
    // - debug: 10.8 s, peak RSS 1.36 GB; the binary then aborts with a stack overflow on the 8 MiB main thread
    //   (see `stack.*` in known-failures/findings.txt);
    // - release: stopped after 14 min at 18 GB RSS, unfinished. Release, smaller: 100 x 20 = 4.6 s / 453 MB,
    //   230 x 20 = 21.7 s / 1.15 GB, 230 x 60 = 186 s / 4.8 GB (super-linear: the expansion is one chained expression).
    // Smaller sizes, debug: 230 x 20 = 1.4 s / 372 MB, 230 x 60 = 4.1 s / 748 MB, 400 x 60 = 8.2 s / 1.21 GB.
    let (elapsed, ran) = compile_big_schema(500, 60);
    eprintln!("500 x 60 schema: debug build in {elapsed:?}; run: {ran}");
}

// ---- stack use of the expansion ---------------------------------------------------------------------------------

/// 230 tables x 20 columns, the size the issue names ("a 230-table real-world schema"), each table with a foreign key to
/// `root` and a unique constraint.
macro_rules! tables_230 {
    ($($t:ident)*) => {
        schema! {
            enum st { "a", "b" }
            table root { id: bigint().primary_key() }
            $(
                table $t {
                    id: bigint().primary_key(),
                    c01: bigint().not_null().default(0),
                    c02: st(),
                    c03: numeric(18, 2),
                    c04: timestamptz(3),
                    c05: text(),
                    c06: bigint().not_null().default(0),
                    c07: st(),
                    c08: numeric(18, 2),
                    c09: timestamptz(3),
                    c10: text(),
                    c11: bigint().not_null().default(0),
                    c12: st(),
                    c13: numeric(18, 2),
                    c14: timestamptz(3),
                    c15: text(),
                    c16: bigint().not_null().default(0),
                    c17: st(),
                    c18: numeric(18, 2),
                    c19: timestamptz(3),
                    root_id: bigint().references(root.id).on_delete(cascade),
                    unique([c01, c02]),
                }
            )*
        }
    };
}

fn model_230_tables() -> Model {
    tables_230! {
        t000 t001 t002 t003 t004 t005 t006 t007 t008 t009 t010 t011 t012 t013 t014 t015 t016 t017 t018 t019 t020 t021
        t022 t023 t024 t025 t026 t027 t028 t029 t030 t031 t032 t033 t034 t035 t036 t037 t038 t039 t040 t041 t042 t043
        t044 t045 t046 t047 t048 t049 t050 t051 t052 t053 t054 t055 t056 t057 t058 t059 t060 t061 t062 t063 t064 t065
        t066 t067 t068 t069 t070 t071 t072 t073 t074 t075 t076 t077 t078 t079 t080 t081 t082 t083 t084 t085 t086 t087
        t088 t089 t090 t091 t092 t093 t094 t095 t096 t097 t098 t099 t100 t101 t102 t103 t104 t105 t106 t107 t108 t109
        t110 t111 t112 t113 t114 t115 t116 t117 t118 t119 t120 t121 t122 t123 t124 t125 t126 t127 t128 t129 t130 t131
        t132 t133 t134 t135 t136 t137 t138 t139 t140 t141 t142 t143 t144 t145 t146 t147 t148 t149 t150 t151 t152 t153
        t154 t155 t156 t157 t158 t159 t160 t161 t162 t163 t164 t165 t166 t167 t168 t169 t170 t171 t172 t173 t174 t175
        t176 t177 t178 t179 t180 t181 t182 t183 t184 t185 t186 t187 t188 t189 t190 t191 t192 t193 t194 t195 t196 t197
        t198 t199 t200 t201 t202 t203 t204 t205 t206 t207 t208 t209 t210 t211 t212 t213 t214 t215 t216 t217 t218 t219
        t220 t221 t222 t223 t224 t225 t226 t227 t228 t229
    }
}

const STACK_CHILD: &str = "DIESEL_KIT_STACK_CHILD";

#[test]
#[ignore = "run by `a_230_table_schema_builds_on_a_2_mib_stack` in a child process"]
fn stack_child() {
    if std::env::var(STACK_CHILD).is_err() {
        return;
    }
    let tables = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| model_230_tables().tables.len())
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(tables, 231);
}

#[test]
fn a_230_table_schema_builds_on_a_2_mib_stack() {
    // 2 MiB is the default stack of a test thread and of a Tokio worker. Building the model is plain data
    // construction; it must not need more stack as the schema grows. A stack overflow aborts the process, so the
    // model is built in a child process (this test binary, `stack_child`).
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "stack_child", "--nocapture"])
        .env(STACK_CHILD, "1")
        .output()
        .unwrap();
    let crashed = !status.status.success();
    let id = if cfg!(debug_assertions) {
        "stack.debug_230_tables_on_2_mib"
    } else {
        "stack.release_230_tables_on_2_mib"
    };
    known_failure(id, || {
        assert!(
            !crashed,
            "child failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    });
}
