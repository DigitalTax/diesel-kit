//! `Model::schema_rs` (issue #4, `docs/schema-rs.md`): Diesel's `schema.rs` generated offline.
//!
//! The contract is "equivalent to `diesel print-schema` (Diesel 2.4) for a migrated database, and it compiles with
//! Diesel 2.4". So the core of this suite is differential: each model is migrated into a throwaway PostgreSQL
//! database with SQL written here (not by the library), `diesel print-schema` prints it, and the bytes must match.
//!
//! Gated checks (skipped, with a message, unless enabled):
//! - `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432>`: the differential tests. They need
//!   `diesel` 2.4 (`DIESEL_KIT_DIESEL_CLI=<path>`, default `target/diesel-cli/bin/diesel`), installed with
//!   `cargo install diesel_cli --version 2.4.0 --locked --no-default-features --features postgres-bundled
//!   --root target/diesel-cli`, and `rustfmt` on the `PATH` (print-schema formats through it). For example
//!   `docker run --rm -d --name dk4-pg -e POSTGRES_PASSWORD=x -p 55418:5432 postgres:16-alpine`.
//!   `DIESEL_KIT_RANDOM_SCHEMAS=<n>` sets how many random schemas the seeded differential tries (default 40).
//! - `DIESEL_KIT_COMPILE=1`: the generated sources are compiled (`cargo check`) against `diesel` 2.4 in a scratch
//!   crate under `target/schema-rs-compile`, and the reported column feature is checked to be the minimal one.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::format_collect,
    reason = "tests"
)]

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::known_failure;
use diesel_kit::model::Column;
use diesel_kit::model::{
    Enum, ForeignKey, Index, IndexColumn, Model, ObjectName, PrimaryKey, SqlObject, SqlObjectKind,
    SqlType, Table, Unique,
};
use diesel_kit::schema_rs::{ColumnCountFeature, SchemaRs, SchemaRsError, SchemaRsOptions};

// ---- helpers ---------------------------------------------------------------------------------------------------

fn public(name: &str) -> ObjectName {
    ObjectName::public(name)
}

fn on(schema: &str, name: &str) -> ObjectName {
    ObjectName::new(schema, name)
}

fn col(name: &str, ty: SqlType) -> Column {
    Column::new(name, ty)
}

/// A table with an `id integer` primary key.
fn table(name: ObjectName) -> Table {
    Table::new(name)
        .column(col("id", SqlType::Integer).not_null())
        .primary_key(PrimaryKey::new(["id"]))
}

fn enums_on() -> SchemaRsOptions {
    SchemaRsOptions::default()
}

fn enums_off() -> SchemaRsOptions {
    SchemaRsOptions::default().rust_enums(false)
}

fn generate(m: &Model) -> Result<SchemaRs, SchemaRsError> {
    m.schema_rs(&enums_on())
}

fn source(m: &Model) -> String {
    match generate(m) {
        Ok(out) => out.source,
        Err(e) => panic!("schema_rs failed: {e} ({e:?})"),
    }
}

fn err(m: &Model) -> SchemaRsError {
    match generate(m) {
        Ok(out) => panic!("expected an error, got:\n{}", out.source),
        Err(e) => e,
    }
}

/// xorshift64*: deterministic, no dependency (same generator as `adversarial.rs`).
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
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

// ---- the models the differential and compile checks share --------------------------------------------------------

fn n63(c: char) -> String {
    c.to_string().repeat(63)
}

/// Every type of `SqlType` (except `Custom`), nullable and not, in arrays of one and two dimensions.
fn all_types() -> Model {
    let base = [
        ("smallint", SqlType::SmallInt),
        ("integer", SqlType::Integer),
        ("bigint", SqlType::BigInt),
        (
            "numeric",
            SqlType::Numeric {
                precision: None,
                scale: None,
            },
        ),
        (
            "numeric_10_2",
            SqlType::Numeric {
                precision: Some(10),
                scale: Some(2),
            },
        ),
        (
            "numeric_5",
            SqlType::Numeric {
                precision: Some(5),
                scale: None,
            },
        ),
        ("real", SqlType::Real),
        ("double", SqlType::DoublePrecision),
        ("boolean", SqlType::Boolean),
        ("text", SqlType::Text),
        ("varchar", SqlType::Varchar(None)),
        ("varchar_12", SqlType::Varchar(Some(12))),
        ("varchar_1", SqlType::Varchar(Some(1))),
        ("char", SqlType::Char(None)),
        ("char_3", SqlType::Char(Some(3))),
        ("uuid", SqlType::Uuid),
        ("date", SqlType::Date),
        (
            "time",
            SqlType::Time {
                precision: None,
                with_time_zone: false,
            },
        ),
        (
            "time_3",
            SqlType::Time {
                precision: Some(3),
                with_time_zone: false,
            },
        ),
        (
            "timetz",
            SqlType::Time {
                precision: None,
                with_time_zone: true,
            },
        ),
        (
            "timestamp",
            SqlType::Timestamp {
                precision: None,
                with_time_zone: false,
            },
        ),
        (
            "timestamp_0",
            SqlType::Timestamp {
                precision: Some(0),
                with_time_zone: false,
            },
        ),
        (
            "timestamptz",
            SqlType::Timestamp {
                precision: None,
                with_time_zone: true,
            },
        ),
        (
            "timestamptz_6",
            SqlType::Timestamp {
                precision: Some(6),
                with_time_zone: true,
            },
        ),
        ("interval", SqlType::Interval { precision: None }),
        ("interval_2", SqlType::Interval { precision: Some(2) }),
        ("bytea", SqlType::Bytea),
        ("json", SqlType::Json),
        ("jsonb", SqlType::Jsonb),
        ("inet", SqlType::Inet),
        ("cidr", SqlType::Cidr),
    ];
    // 31 types x 4 forms = 124 columns + id: one wide table per form keeps each under 64 columns
    let mut m = Model::new();
    for (suffix, nullable, dims) in [
        ("null", true, 0),
        ("not_null", false, 0),
        ("arr", true, 1),
        ("arr2_not_null", false, 2),
    ] {
        let mut t = table(public(&format!("types_{suffix}")));
        for (name, ty) in &base {
            let mut ty = ty.clone();
            for _ in 0..dims {
                ty = ty.array();
            }
            let mut c = col(name, ty);
            if !nullable {
                c = c.not_null();
            }
            t = t.column(c);
        }
        m = m.with_table(t);
    }
    m
}

/// `Custom` types: built-in types Diesel has a SQL type for, built-in types it has none for, and common spellings.
fn custom_builtins() -> Model {
    let types = [
        "money",
        "macaddr",
        "macaddr8",
        "oid",
        "int4range",
        "int8range",
        "daterange",
        "numrange",
        "tsrange",
        "tstzrange",
        "int4multirange",
        "tsvector",
        "tsquery",
        "xml",
        "point",
        "line",
        "lseg",
        "box",
        "path",
        "polygon",
        "circle",
        "bit",
        "bit(3)",
        "varbit",
        "bit varying(5)",
        "name",
        "regclass",
        "pg_lsn",
        "txid_snapshot",
        "jsonpath",
        "xid",
        "xid8",
        "cid",
        "tid",
        "regproc",
        "regprocedure",
        "regtype",
        "regnamespace",
        "regrole",
        "regconfig",
        "pg_snapshot",
        "refcursor",
        "int2vector",
        "oidvector",
        "\"char\"",
        "float4",
        "float8",
        "int2",
        "int4",
        "int8",
        "bool",
        "bpchar",
        "timestamptz",
        "timetz",
        "inet[]",
        "tsvector[]",
        "money[]",
    ];
    let mut t = table(public("customs"));
    for (i, sql) in types.iter().enumerate() {
        t = t.column(col(&format!("c{i:02}"), SqlType::Custom((*sql).to_owned())));
    }
    Model::new().with_table(t)
}

/// `Custom` types written the way `format_type()` or a person writes them.
fn custom_spellings() -> Model {
    let types = [
        "integer",
        "INTEGER",
        "Int4",
        "int",
        "smallint",
        "bigint",
        "real",
        "double precision",
        "DOUBLE   PRECISION",
        "boolean",
        "character varying",
        "character",
        "char",
        "character(4)",
        "varchar(10)",
        "decimal",
        "decimal(10,2)",
        "numeric(10, 2)",
        "timestamp without time zone",
        "timestamp with time zone",
        "time without time zone",
        "time with time zone",
        "timestamp(3) with time zone",
        "time(2) without time zone",
        "pg_catalog.int4",
        "pg_catalog.tsvector",
        "integer[]",
        "text[][]",
        "double precision[]",
        "text []",
        "public.mood",
        "\"mood\"",
        "mood[]",
    ];
    let mut t = table(public("spellings"));
    for (i, sql) in types.iter().enumerate() {
        t = t.column(col(&format!("c{i:02}"), SqlType::Custom((*sql).to_owned())));
    }
    Model::new()
        .with_enum(Enum::new(public("mood"), ["sad", "ok"]))
        .with_table(t)
}

/// Types from extensions: `citext` (Diesel has a type), `hstore`, and `ltree` in another schema.
fn custom_extensions() -> (Model, &'static str) {
    let m = Model::new().with_schema("extensions").with_table(
        table(public("ext"))
            .column(col("ci", SqlType::Custom("citext".into())))
            .column(col("ci_arr", SqlType::Custom("citext[]".into())))
            .column(col("h", SqlType::Custom("hstore".into())).not_null())
            .column(col("path", SqlType::Custom("extensions.ltree".into()))),
    );
    (
        m,
        "CREATE EXTENSION citext; CREATE EXTENSION hstore; CREATE SCHEMA extensions; \
         CREATE EXTENSION ltree SCHEMA extensions;",
    )
}

/// Every `joinable!` rule of the contract.
fn joinables() -> Model {
    let int = || SqlType::Integer;
    Model::new()
        .with_table(table(public("users")))
        // single foreign key -> joinable
        .with_table(
            table(public("posts"))
                .column(col("author_id", int()).not_null())
                .foreign_key(ForeignKey::new(["author_id"], public("users"), ["id"])),
        )
        // several foreign keys to one table -> none
        .with_table(
            table(public("messages"))
                .column(col("from_id", int()).not_null())
                .column(col("to_id", int()))
                .foreign_key(ForeignKey::new(["from_id"], public("users"), ["id"]))
                .foreign_key(ForeignKey::new(["to_id"], public("users"), ["id"])),
        )
        // reciprocal -> none
        .with_table(
            table(public("x"))
                .column(col("y_id", int()))
                .foreign_key(ForeignKey::new(["y_id"], public("y"), ["id"])),
        )
        .with_table(
            table(public("y"))
                .column(col("x_id", int()))
                .foreign_key(ForeignKey::new(["x_id"], public("x"), ["id"])),
        )
        // self reference -> none
        .with_table(
            table(public("nodes"))
                .column(col("parent_id", int()))
                .foreign_key(ForeignKey::new(["parent_id"], public("nodes"), ["id"])),
        )
        // compound key to a composite primary key -> none; its single key to posts -> joinable
        .with_table(
            Table::new(public("comments"))
                .column(col("post_id", int()).not_null())
                .column(col("n", int()).not_null())
                .column(col("body", SqlType::Text))
                .primary_key(PrimaryKey::new(["post_id", "n"]))
                .foreign_key(ForeignKey::new(["post_id"], public("posts"), ["id"])),
        )
        .with_table(
            Table::new(public("comment_likes"))
                .column(col("post_id", int()).not_null())
                .column(col("n", int()).not_null())
                .column(col("user_id", int()).not_null())
                .primary_key(PrimaryKey::new(["post_id", "n", "user_id"]))
                .foreign_key(ForeignKey::new(
                    ["post_id", "n"],
                    public("comments"),
                    ["post_id", "n"],
                ))
                .foreign_key(ForeignKey::new(["user_id"], public("users"), ["id"])),
        )
        // a key to a unique column that is not the primary key
        .with_table(
            table(public("accounts"))
                .column(col("code", int()).not_null())
                .unique(Unique::new(["code"])),
        )
        .with_table(
            table(public("ledger"))
                .column(col("account_code", int()))
                .foreign_key(ForeignKey::new(
                    ["account_code"],
                    public("accounts"),
                    ["code"],
                )),
        )
        // one key each way, but between different column pairs
        .with_table(
            table(public("a1"))
                .column(col("b", int()).not_null())
                .unique(Unique::new(["b"])),
        )
        .with_table(
            table(public("b1"))
                .column(col("a", int()))
                .foreign_key(ForeignKey::new(["a"], public("a1"), ["b"]))
                .column(col("a2", int()))
                .foreign_key(ForeignKey::new(["a2"], public("a1"), ["id"])),
        )
        // the primary key column is the foreign key (one-to-one)
        .with_table(table(public("profiles")).foreign_key(ForeignKey::new(
            ["id"],
            public("users"),
            ["id"],
        )))
        // a key into a hidden table
        .with_table(table(public("__hidden_parent")))
        .with_table(
            table(public("hidden_child"))
                .column(col("p", int()))
                .foreign_key(ForeignKey::new(["p"], public("__hidden_parent"), ["id"])),
        )
}

/// Several schemas, foreign keys inside and across them, enums used across them.
fn several_schemas() -> Model {
    Model::new()
        .with_schema("billing")
        .with_schema("audit")
        .with_schema("empty")
        .with_enum(Enum::new(public("mood"), ["sad", "happy"]))
        .with_enum(Enum::new(on("billing", "status"), ["draft", "issued"]))
        .with_table(table(public("orgs")).column(col("name", SqlType::Text).not_null()))
        .with_table(
            table(on("billing", "invoices"))
                .column(col("org_id", SqlType::Integer).not_null())
                .column(col("status", SqlType::Enum(on("billing", "status"))).not_null())
                .column(col("m", SqlType::Enum(public("mood"))))
                .foreign_key(ForeignKey::new(["org_id"], public("orgs"), ["id"])),
        )
        .with_table(
            table(on("billing", "lines"))
                .column(col("invoice_id", SqlType::Integer).not_null())
                .foreign_key(ForeignKey::new(
                    ["invoice_id"],
                    on("billing", "invoices"),
                    ["id"],
                )),
        )
        .with_table(
            table(public("payments"))
                .column(col("invoice_id", SqlType::Integer))
                .column(col("st", SqlType::Enum(on("billing", "status")).array()))
                .foreign_key(ForeignKey::new(
                    ["invoice_id"],
                    on("billing", "invoices"),
                    ["id"],
                )),
        )
        .with_table(
            table(on("audit", "events"))
                .column(col("line_id", SqlType::Integer))
                .foreign_key(ForeignKey::new(["line_id"], on("billing", "lines"), ["id"])),
        )
        .with_table(table(on("audit", "__internal")))
}

/// Enums in several schemas with odd labels; one unused, one without labels, one named like a Diesel type.
fn odd_enums() -> Model {
    Model::new()
        .with_schema("s2")
        .with_schema("Fancy Schema")
        .with_enum(Enum::new(
            public("mood"),
            [
                "sad",
                "ok",
                "very-happy",
                "with space",
                "2fast",
                "it's",
                "a\"b",
                "q\"#w",
                "ñandú",
                "Self",
                "match",
                "HTTPServer",
                "snake_case_label",
                "ABc",
                "x".repeat(63).as_str(),
            ],
        ))
        .with_enum(Enum::new(public("unused"), ["a"]))
        .with_enum(Enum::new(public("json"), ["j"]))
        .with_enum(Enum::new(public("2d"), ["x"]))
        .with_enum(Enum::new(on("s2", "status"), ["draft", "issued"]))
        .with_enum(Enum::new(on("Fancy Schema", "Odd Type"), ["p", "Q"]))
        .with_enum(Enum::new(on("s2", "only_in_arrays"), ["a", "b"]))
        .with_table(
            table(public("people"))
                .column(col("mood", SqlType::Enum(public("mood"))).not_null())
                .column(col("moods", SqlType::Enum(public("mood")).array()))
                .column(col("j", SqlType::Enum(public("json"))))
                .column(col("d", SqlType::Enum(public("2d"))))
                .column(col("s", SqlType::Enum(on("s2", "status")))),
        )
        .with_table(
            table(on("s2", "things"))
                .column(col("s", SqlType::Enum(on("s2", "status"))).not_null())
                .column(col(
                    "arr",
                    SqlType::Enum(on("s2", "only_in_arrays")).array(),
                ))
                .column(col("m", SqlType::Enum(public("mood")))),
        )
        .with_table(
            table(on("Fancy Schema", "Odd Table"))
                .column(col("o", SqlType::Enum(on("Fancy Schema", "Odd Type")))),
        )
}

/// Odd, unicode, keyword and 63-byte names.
fn odd_names() -> Model {
    let long_schema = n63('s');
    let long_table = n63('t');
    let long_col = n63('c');
    let ny = format!("{}x", "ñ".repeat(31)); // 63 bytes
    let mut weird = Table::new(public("table"))
        .column(col("id", SqlType::Integer).not_null())
        .primary_key(PrimaryKey::new(["id"]));
    for name in [
        "type",
        "match",
        "self",
        "Self",
        "crate",
        "super",
        "fn",
        "async",
        "columns",
        "is_nullable",
        "__x",
        "__y_",
        "2fa",
        "My Col",
        "a-b",
        "with\"quote",
        "it's",
        "ñandú",
        "🦀",
        "e\u{301}",
        "UPPER",
        "camelCase",
        "x ",
        "  lead",
        "table_",
        long_col.as_str(),
        ny.as_str(),
    ] {
        weird = weird.column(col(name, SqlType::Integer));
    }
    Model::new()
        .with_schema(long_schema.clone())
        .with_schema("Fancy Schema")
        .with_schema("9s")
        .with_schema("type")
        .with_schema("ñandú")
        .with_table(weird)
        .with_table(table(public("2things")))
        .with_table(table(public("Weird Name")))
        .with_table(table(public("Users")))
        .with_table(table(public("🦀")))
        .with_table(table(public("_x")))
        .with_table(table(public("x_")))
        .with_table(table(public(&long_table)).column(col(&long_table, SqlType::Text)))
        .with_table(table(public("t")).column(col("t", SqlType::Text)))
        .with_table(
            table(on(&long_schema, &long_table))
                .column(col("p", SqlType::Integer))
                .foreign_key(ForeignKey::new(["p"], on(&long_schema, "short"), ["id"])),
        )
        .with_table(table(on(&long_schema, "short")))
        .with_table(table(on("Fancy Schema", "Odd Table")))
        .with_table(table(on("9s", "nine")))
        .with_table(table(on("type", "match")))
        .with_table(table(on("ñandú", "ñ")))
}

/// Composite primary keys in another order than the columns.
fn composite_keys() -> Model {
    Model::new()
        .with_table(
            Table::new(public("pairs"))
                .column(col("a", SqlType::Integer).not_null())
                .column(col("b", SqlType::Text).not_null())
                .column(col("c", SqlType::Uuid))
                .primary_key(PrimaryKey::new(["b", "a"])),
        )
        .with_table(
            Table::new(public("only_key"))
                .column(col("k", SqlType::BigInt).not_null())
                .primary_key(PrimaryKey::new(["k"])),
        )
        .with_table(
            Table::new(public("text_key"))
                .column(col("code", SqlType::Varchar(Some(8))).not_null())
                .column(col("note", SqlType::Varchar(Some(8))))
                .primary_key(PrimaryKey::new(["code"]).named("tk")),
        )
}

/// `n` columns: the id and `n - 1` of rotating types.
fn wide(name: &str, n: usize) -> Table {
    let mut t = table(public(name));
    for c in 1..n {
        let ty = match c % 5 {
            0 => SqlType::Integer,
            1 => SqlType::Text,
            2 => SqlType::Timestamp {
                precision: None,
                with_time_zone: true,
            },
            3 => SqlType::Numeric {
                precision: Some(10),
                scale: Some(2),
            },
            _ => SqlType::Jsonb,
        };
        let mut column = col(&format!("c{c:03}"), ty);
        if c % 2 == 0 {
            column = column.not_null();
        }
        t = t.column(column);
    }
    t
}

fn wide_89() -> Model {
    Model::new()
        .with_table(wide("wide", 89))
        .with_table(table(public("narrow")))
}

/// Hidden (`__`) tables, alone and next to visible ones, without primary keys.
fn hidden() -> Model {
    Model::new()
        .with_schema("s")
        .with_table(
            Table::new(public("__diesel_schema_migrations")).column(col("version", SqlType::Text)),
        )
        .with_table(Table::new(public("__x")).column(col("a", SqlType::Integer)))
        .with_table(Table::new(on("s", "__only")).column(col("a", SqlType::Integer)))
        .with_table(table(public("_one_underscore")))
        .with_table(table(public("visible")))
}

fn empty() -> Model {
    Model::new()
}

fn only_hidden() -> Model {
    Model::new().with_table(table(public("__h")))
}

fn only_other_schema() -> Model {
    Model::new()
        .with_schema("b")
        .with_enum(Enum::new(public("mood"), ["a"]))
        .with_table(table(on("b", "t")).column(col("m", SqlType::Enum(public("mood")))))
}

/// Many tables with short names (at most 10 characters): rustfmt fills `allow_tables_to_appear_in_same_query!` lines
/// with them instead of one per line once they no longer fit on one line.
fn many_short_tables() -> Model {
    let mut m = Model::new().with_schema("s");
    for i in 0..40 {
        m = m.with_table(table(public(&format!("t{i:02}"))));
        m = m.with_table(table(on("s", &format!("tbl_{i:06}"))));
    }
    m
}

/// A realistic `SaaS` slice: what the issue is about.
fn saas() -> Model {
    let ts = || SqlType::Timestamp {
        precision: Some(3),
        with_time_zone: true,
    };
    Model::new()
        .with_schema("billing")
        .with_enum(Enum::new(
            on("billing", "invoice_status"),
            ["draft", "issued", "paid"],
        ))
        .with_table(
            Table::new(public("organizations"))
                .column(col("id", SqlType::Uuid).not_null())
                .column(col("name", SqlType::Text).not_null())
                .column(col("tax_id", SqlType::Varchar(Some(16))))
                .column(col("created_at", ts()).not_null())
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table(
            Table::new(public("users"))
                .column(col("id", SqlType::Uuid).not_null())
                .column(col("organization_id", SqlType::Uuid).not_null())
                .column(col("email", SqlType::Varchar(Some(320))).not_null())
                .column(col("roles", SqlType::Text.array()).not_null())
                .primary_key(PrimaryKey::new(["id"]))
                .foreign_key(ForeignKey::new(
                    ["organization_id"],
                    public("organizations"),
                    ["id"],
                )),
        )
        .with_table(
            Table::new(on("billing", "invoices"))
                .column(col("id", SqlType::Uuid).not_null())
                .column(col("organization_id", SqlType::Uuid).not_null())
                .column(col("number", SqlType::Varchar(Some(32))).not_null())
                .column(col("status", SqlType::Enum(on("billing", "invoice_status"))).not_null())
                .column(col("total_cents", SqlType::BigInt).not_null())
                .column(col("tags", SqlType::Text.array()).not_null())
                .column(col("created_at", ts()).not_null())
                .column(col("deleted_at", ts()))
                .primary_key(PrimaryKey::new(["id"]))
                .unique(Unique::new(["organization_id", "number"]))
                .index(Index::new(
                    "invoices_org_idx",
                    [IndexColumn::column("organization_id")],
                ))
                .foreign_key(ForeignKey::new(
                    ["organization_id"],
                    public("organizations"),
                    ["id"],
                )),
        )
        .with_table(
            Table::new(on("billing", "invoice_lines"))
                .column(col("invoice_id", SqlType::Uuid).not_null())
                .column(col("position", SqlType::SmallInt).not_null())
                .column(
                    col(
                        "amount",
                        SqlType::Numeric {
                            precision: Some(18),
                            scale: Some(2),
                        },
                    )
                    .not_null(),
                )
                .primary_key(PrimaryKey::new(["invoice_id", "position"]))
                .foreign_key(ForeignKey::new(
                    ["invoice_id"],
                    on("billing", "invoices"),
                    ["id"],
                )),
        )
}

/// Every named model (the extension one needs its prelude, so it is listed apart).
fn cases() -> Vec<(&'static str, Model)> {
    vec![
        ("all_types", all_types()),
        ("custom_builtins", custom_builtins()),
        ("custom_spellings", custom_spellings()),
        ("custom_extensions", custom_extensions().0),
        ("joinables", joinables()),
        ("several_schemas", several_schemas()),
        ("odd_enums", odd_enums()),
        ("odd_names", odd_names()),
        ("composite_keys", composite_keys()),
        ("wide_89", wide_89()),
        ("hidden", hidden()),
        ("empty", empty()),
        ("only_hidden", only_hidden()),
        ("only_other_schema", only_other_schema()),
        ("saas", saas()),
        ("many_short_tables", many_short_tables()),
    ]
}

// ---- functional (offline) ------------------------------------------------------------------------------------------

#[test]
fn options_default_to_rust_enums() {
    assert!(SchemaRsOptions::default().rust_enums);
    assert!(!SchemaRsOptions::default().rust_enums(false).rust_enums);
    assert!(
        SchemaRsOptions::default()
            .rust_enums(false)
            .rust_enums(true)
            .rust_enums
    );
}

#[test]
fn the_named_models_are_valid_and_generate() {
    for (name, m) in cases() {
        assert_eq!(m.validate(), Ok(()), "{name}: the test model must be valid");
        for opts in [enums_on(), enums_off()] {
            let out = m
                .schema_rs(&opts)
                .unwrap_or_else(|e| panic!("{name}: {e} ({e:?})"));
            assert!(
                out.source
                    .starts_with("// @generated automatically by Diesel CLI.\n"),
                "{name}"
            );
            assert!(out.source.ends_with('\n'), "{name}");
        }
    }
}

#[test]
fn empty_model_is_the_header_only() {
    assert_eq!(
        source(&empty()),
        "// @generated automatically by Diesel CLI.\n"
    );
    assert_eq!(
        source(&only_hidden()),
        "// @generated automatically by Diesel CLI.\n"
    );
}

#[test]
fn hidden_tables_are_skipped_and_need_no_primary_key() {
    let out = generate(&hidden()).unwrap();
    assert!(!out.source.contains("__"), "{}", out.source);
    assert!(
        !out.source.contains("pub mod s"),
        "a schema with only hidden tables has no module"
    );
    assert!(out.source.contains("_one_underscore"));
}

#[test]
fn hidden_tables_do_not_count_for_the_column_feature() {
    let m = Model::new()
        .with_table(Table::new(public("__wide")).column(col("a", SqlType::Integer)))
        .with_table(wide("__wider", 200))
        .with_table(table(public("t")));
    let out = generate(&m).unwrap();
    assert_eq!(out.max_columns, 1);
    assert_eq!(out.column_feature, ColumnCountFeature::Default32);
}

#[test]
fn column_feature_thresholds() {
    for (n, feature, cargo) in [
        (1, ColumnCountFeature::Default32, None),
        (32, ColumnCountFeature::Default32, None),
        (33, ColumnCountFeature::Columns64, Some("64-column-tables")),
        (64, ColumnCountFeature::Columns64, Some("64-column-tables")),
        (
            65,
            ColumnCountFeature::Columns128,
            Some("128-column-tables"),
        ),
        (
            89,
            ColumnCountFeature::Columns128,
            Some("128-column-tables"),
        ),
        (
            128,
            ColumnCountFeature::Columns128,
            Some("128-column-tables"),
        ),
    ] {
        let m = Model::new()
            .with_table(wide("w", n))
            .with_table(table(public("small")));
        let out = generate(&m).unwrap();
        assert_eq!(out.max_columns, n, "{n} columns");
        assert_eq!(out.column_feature, feature, "{n} columns");
        assert_eq!(out.column_feature.cargo_feature(), cargo, "{n} columns");
    }
    // the widest table of any schema counts
    let m = Model::new()
        .with_schema("s")
        .with_table(table(public("p")))
        .with_table(
            Table::new(on("s", "w"))
                .column(col("id", SqlType::Integer))
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table({
            let mut t = wide("x", 70);
            t.name = on("s", "x");
            t
        });
    assert_eq!(generate(&m).unwrap().max_columns, 70);
}

#[test]
fn max_length_only_for_scalar_varchar_and_char() {
    let m = Model::new().with_table(
        table(public("t"))
            .column(col("v", SqlType::Varchar(Some(12))))
            .column(col("c", SqlType::Char(None)))
            .column(col("va", SqlType::Varchar(Some(5)).array()))
            .column(col("t", SqlType::Text)),
    );
    let s = source(&m);
    assert!(
        s.contains("#[max_length = 12]\n        v -> Nullable<Varchar>,"),
        "{s}"
    );
    assert!(
        s.contains("#[max_length = 1]\n        c -> Nullable<Bpchar>,"),
        "{s}"
    );
    assert!(
        s.contains("va -> Nullable<Array<Nullable<Varchar>>>,"),
        "{s}"
    );
    assert_eq!(s.matches("max_length").count(), 2, "{s}");
}

#[test]
fn enum_labels_with_backslash_or_control_characters_are_escaped() {
    // documented difference: print-schema writes them raw
    let m = Model::new()
        .with_enum(Enum::new(
            public("e"),
            ["a\\b", "tab\there", "nl\nx", "plain"],
        ))
        .with_table(table(public("t")).column(col("e", SqlType::Enum(public("e")))));
    let s = source(&m);
    assert!(s.contains(r#"#[diesel(rename = "a\\b")]"#), "{s}");
    assert!(s.contains(r#"#[diesel(rename = "tab\there")]"#), "{s}");
    assert!(s.contains(r#"#[diesel(rename = "nl\nx")]"#), "{s}");
    assert!(
        !s.contains("nl\nx"),
        "no raw newline inside a literal:\n{s}"
    );
}

#[test]
fn rust_enums_off_has_no_rust_types() {
    let s = odd_enums().schema_rs(&enums_off()).unwrap().source;
    assert!(!s.contains("rust_types"), "{s}");
    assert!(!s.contains("diesel::types::Enum"), "{s}");
    assert!(s.contains("#[diesel(enum_type)]"), "{s}");
    let on = source(&odd_enums());
    assert!(on.contains("pub mod rust_types"), "{on}");
}

#[test]
fn enums_without_labels_stay_plain_custom_types() {
    let m = Model::new()
        .with_enum(Enum::new(public("nothing"), Vec::<String>::new()))
        .with_table(table(public("t")).column(col("n", SqlType::Enum(public("nothing")))));
    let s = source(&m);
    assert!(s.contains("pub struct Nothing;"), "{s}");
    assert!(!s.contains("pub enum Nothing"), "{s}");
}

#[test]
fn primary_key_columns_are_not_nullable_even_if_the_model_says_so() {
    // a hand-built model `validate` would reject; PostgreSQL makes key columns NOT NULL anyway
    let m = Model::new().with_table(
        Table::new(public("t"))
            .column(col("a", SqlType::Integer))
            .column(col("b", SqlType::Integer))
            .primary_key(PrimaryKey::new(["b", "a"])),
    );
    let s = source(&m);
    assert!(
        s.contains("t (b, a) {\n        a -> Int4,\n        b -> Int4,\n"),
        "{s}"
    );
}

#[test]
fn length_modifiers_of_custom_types_give_no_max_length() {
    // equivalent to print-schema: `#[max_length]` for `bit(3)`, `varchar(10)` and `character` (length 1)
    let m = Model::new().with_table(
        table(public("t"))
            .column(col("b", SqlType::Custom("bit(3)".into())))
            .column(col("v", SqlType::Custom("varchar(10)".into())))
            .column(col("c", SqlType::Custom("character".into()))),
    );
    let s = source(&m);
    assert!(
        s.contains("#[max_length = 3]\n        b -> Nullable<Bit>,"),
        "{s}"
    );
    assert!(
        s.contains("#[max_length = 10]\n        v -> Nullable<Varchar>,"),
        "{s}"
    );
    assert!(
        s.contains("#[max_length = 1]\n        c -> Nullable<Bpchar>,"),
        "{s}"
    );
    assert!(s.contains("c -> Nullable<Bpchar>,"), "{s}");
}

#[test]
fn names_that_map_to_nothing_still_give_valid_identifiers() {
    // `heck` turns `🦀`, `-` and `_` into an empty name; print-schema then emits `_`, which is not a valid variant or
    // type name (rustfmt rejects the file). The generated schema.rs must compile, or the model be refused.
    for label in ["🦀", "-", "_"] {
        let m = Model::new()
            .with_enum(Enum::new(public("e"), [label, "ok"]))
            .with_table(table(public("t")).column(col("e", SqlType::Enum(public("e")))));
        known_failure("schema_rs.underscore_variant", || {
            if let Ok(out) = generate(&m) {
                assert!(
                    !out.source.contains("        _,\n"),
                    "label {label:?} became the variant `_`:\n{}",
                    out.source
                );
            }
        });
    }
    for name in ["🦀", "-", "_"] {
        let m = Model::new()
            .with_enum(Enum::new(public(name), ["a"]))
            .with_table(table(public("t")).column(col("e", SqlType::Enum(public(name)))));
        known_failure("schema_rs.underscore_type", || {
            if let Ok(out) = generate(&m) {
                assert!(
                    !out.source.contains("pub struct _;") && !out.source.contains("pub enum _ "),
                    "enum {name:?} became the type `_`:\n{}",
                    out.source
                );
            }
        });
    }
}

#[test]
fn unused_enums_are_not_emitted() {
    let m = Model::new()
        .with_enum(Enum::new(public("unused"), ["a"]))
        .with_table(table(public("t")));
    assert!(!source(&m).contains("Unused"));
}

// ---- documented errors -------------------------------------------------------------------------------------------

#[test]
fn table_without_primary_key_is_an_error() {
    let m = Model::new()
        .with_table(table(public("ok")))
        .with_table(Table::new(public("no_pk")).column(col("a", SqlType::Integer)));
    assert_eq!(err(&m), SchemaRsError::NoPrimaryKey(public("no_pk")));
    let m =
        Model::new().with_table(Table::new(on("s", "no_pk")).column(col("a", SqlType::Integer)));
    assert_eq!(err(&m), SchemaRsError::NoPrimaryKey(on("s", "no_pk")));
    // no columns at all
    let m = Model::new().with_table(Table::new(public("bare")));
    assert_eq!(err(&m), SchemaRsError::NoPrimaryKey(public("bare")));
}

#[test]
fn primary_key_on_a_missing_column_is_an_error() {
    let m = Model::new().with_table(
        Table::new(public("t"))
            .column(col("a", SqlType::Integer))
            .primary_key(PrimaryKey::new(["a", "nope"])),
    );
    assert_eq!(
        err(&m),
        SchemaRsError::UnknownColumn {
            table: public("t"),
            column: "nope".into()
        }
    );
}

#[test]
fn undeclared_enum_is_an_error() {
    for ty in [
        SqlType::Enum(public("ghost")),
        SqlType::Enum(public("ghost")).array().array(),
    ] {
        let m = Model::new().with_table(table(public("t")).column(col("g", ty)));
        assert_eq!(
            err(&m),
            SchemaRsError::UnknownEnum {
                table: public("t"),
                column: "g".into(),
                enum_name: public("ghost")
            }
        );
    }
    // same name, other schema
    let m = Model::new()
        .with_enum(Enum::new(public("ghost"), ["a"]))
        .with_table(table(public("t")).column(col("g", SqlType::Enum(on("s", "ghost")))));
    assert!(
        matches!(err(&m), SchemaRsError::UnknownEnum { enum_name, .. } if enum_name == on("s", "ghost"))
    );
}

#[test]
fn unreadable_custom_type_is_an_error() {
    for sql in ["", "   ", ".", "a..b", "a.b.c", "\"unterminated", "[]"] {
        let m = Model::new()
            .with_table(table(public("t")).column(col("c", SqlType::Custom(sql.into()))));
        assert_eq!(
            generate(&m).err(),
            Some(SchemaRsError::UnparsableType {
                table: public("t"),
                column: "c".into(),
                sql: sql.into()
            }),
            "{sql:?}"
        );
    }
}

#[test]
fn two_types_with_one_rust_name_are_an_error() {
    let m = Model::new()
        .with_schema("a")
        .with_schema("b")
        .with_enum(Enum::new(on("a", "status"), ["x"]))
        .with_enum(Enum::new(on("b", "status"), ["y"]))
        .with_table(
            table(public("t"))
                .column(col("s1", SqlType::Enum(on("a", "status"))))
                .column(col("s2", SqlType::Enum(on("b", "status")))),
        );
    match err(&m) {
        SchemaRsError::TypeNameCollision {
            rust_name,
            first,
            second,
        } => {
            assert_eq!(rust_name, "Status");
            let got: BTreeSet<String> = [first, second].into();
            assert_eq!(got, ["a.status".to_owned(), "b.status".to_owned()].into());
        }
        e => panic!("{e:?}"),
    }
    // spelled differently in one schema
    let m = Model::new()
        .with_enum(Enum::new(public("my_type"), ["x"]))
        .with_enum(Enum::new(public("My Type"), ["y"]))
        .with_table(
            table(public("t"))
                .column(col("a", SqlType::Enum(public("my_type"))))
                .column(col("b", SqlType::Enum(public("My Type")))),
        );
    assert!(
        matches!(err(&m), SchemaRsError::TypeNameCollision { ref rust_name, .. } if rust_name == "MyType"),
        "{:?}",
        generate(&m)
    );
    // an enum and a custom type
    let m = Model::new()
        .with_enum(Enum::new(public("tsvector"), ["x"]))
        .with_table(
            table(public("t"))
                .column(col("a", SqlType::Enum(public("tsvector"))))
                .column(col("b", SqlType::Custom("tsvector".into()))),
        );
    assert!(
        matches!(err(&m), SchemaRsError::TypeNameCollision { ref rust_name, .. } if rust_name == "Tsvector"),
        "{:?}",
        generate(&m)
    );
    // the same type name in two modules is fine
    let m = Model::new()
        .with_schema("a")
        .with_schema("b")
        .with_enum(Enum::new(on("a", "status"), ["x"]))
        .with_enum(Enum::new(on("b", "status"), ["y"]))
        .with_table(table(on("a", "t")).column(col("s", SqlType::Enum(on("a", "status")))))
        .with_table(table(on("b", "t")).column(col("s", SqlType::Enum(on("b", "status")))));
    assert!(generate(&m).is_ok(), "{:?}", generate(&m));
}

#[test]
fn columns_with_one_rust_name_are_an_error() {
    for (table_name, a, b) in [
        ("t", "a b", "a_b"),
        ("t", "a-b", "a b"),
        ("t", "x", "x"),  // only possible in a hand-built model
        ("t", "t", "t_"), // a column named like its table gets `_`
        ("t", "table", "table_"),
        ("t", "type", "type_"),
        ("t", "2fa", "column_2fa"),
    ] {
        let m = Model::new().with_table(
            table(public(table_name))
                .column(col(a, SqlType::Integer))
                .column(col(b, SqlType::Integer)),
        );
        match generate(&m) {
            Err(SchemaRsError::ColumnNameClash {
                table,
                columns,
                reason,
            }) => {
                assert_eq!(table, public(table_name));
                assert!(
                    columns.contains(&a.to_owned()) && columns.contains(&b.to_owned()),
                    "{columns:?}"
                );
                assert!(!reason.is_empty());
            }
            other => panic!("{a:?}/{b:?}: {other:?}"),
        }
    }
}

#[test]
fn columns_named_like_table_macro_items_are_an_error() {
    for name in [
        "q",
        "star",
        "diesel",
        "dsl",
        "all_columns",
        "SqlType",
        "AllColumns",
        "BoxedQuery",
        "BoxedCloneQuery",
    ] {
        let m = Model::new().with_table(table(public("t")).column(col(name, SqlType::Text)));
        match generate(&m) {
            Err(SchemaRsError::ColumnNameClash { table, columns, .. }) => {
                assert_eq!(table, public("t"));
                assert_eq!(columns, vec![name.to_owned()]);
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    // a name that only becomes one after mapping (`q!` -> `q_`) is fine; the primary key itself may be `q` too
    let m = Model::new().with_table(table(public("t")).column(col("q!", SqlType::Text)));
    assert!(generate(&m).is_ok(), "{:?}", generate(&m));
    let m = Model::new().with_table(
        Table::new(public("t"))
            .column(col("q", SqlType::Integer))
            .primary_key(PrimaryKey::new(["q"])),
    );
    assert!(matches!(
        generate(&m),
        Err(SchemaRsError::ColumnNameClash { .. })
    ));
}

#[test]
fn tables_with_one_rust_name_are_an_error() {
    let m = Model::new()
        .with_table(table(public("a b")))
        .with_table(table(public("a_b")));
    match err(&m) {
        SchemaRsError::TableNameClash { tables, rust_name } => {
            assert_eq!(rust_name, "a_b");
            let got: BTreeSet<ObjectName> = tables.into_iter().collect();
            assert_eq!(got, [public("a b"), public("a_b")].into());
        }
        e => panic!("{e:?}"),
    }
    // other schema: different modules, fine
    let m = Model::new()
        .with_table(table(public("a b")))
        .with_table(table(on("s", "a_b")));
    assert!(generate(&m).is_ok());
    // `table` -> `table_` clashes with a real `table_`
    let m = Model::new()
        .with_table(table(public("table")))
        .with_table(table(public("table_")));
    assert!(
        matches!(err(&m), SchemaRsError::TableNameClash { ref rust_name, .. } if rust_name == "table_")
    );
}

#[test]
fn enum_labels_with_one_variant_name_are_an_error() {
    for (a, b, variant) in [
        ("a b", "a_b", "AB"),
        ("A", "a", "A"),
        ("HTTPServer", "http_server", "HttpServer"),
    ] {
        let m = Model::new()
            .with_enum(Enum::new(public("e"), [a, b]))
            .with_table(table(public("t")).column(col("e", SqlType::Enum(public("e")))));
        assert_eq!(
            err(&m),
            SchemaRsError::DuplicateVariant {
                enum_name: public("e"),
                variant: variant.into()
            },
            "{a:?}/{b:?}"
        );
    }
}

#[test]
fn duplicate_variants_are_no_error_without_rust_enums() {
    known_failure("schema_rs.duplicate_variant_without_rust_enums", || {
        // `--no-generate-rust-enum-types` emits no variants, so nothing collides
        let m = Model::new()
            .with_enum(Enum::new(public("e"), ["A", "a"]))
            .with_table(table(public("t")).column(col("e", SqlType::Enum(public("e")))));
        let r = m.schema_rs(&enums_off());
        assert!(r.is_ok(), "{r:?}");
    });
}

#[test]
fn errors_display_something() {
    let errors = [
        SchemaRsError::NoPrimaryKey(public("t")),
        err(&Model::new().with_table(table(public("t")).column(col("q", SqlType::Text)))),
        err(&Model::new()
            .with_table(table(public("t")).column(col("c", SqlType::Custom(String::new()))))),
    ];
    for e in errors {
        let text = e.to_string();
        assert!(!text.trim().is_empty(), "{e:?}");
        let _: &dyn std::error::Error = &e;
    }
}

// ---- determinism -------------------------------------------------------------------------------------------------

#[test]
fn declaration_order_does_not_change_the_output() {
    let mut rng = Rng(0x5C4E_3A00_0000_0004);
    for (name, m) in cases()
        .into_iter()
        .chain([("random", random_model(&mut Rng(7)))])
    {
        let Ok(expected) = generate(&m) else { continue };
        let again = generate(&m).unwrap();
        assert_eq!(expected, again, "{name}: same model, other bytes");
        for round in 0..20 {
            let mut shuffled = m.clone();
            rng.shuffle(&mut shuffled.tables);
            rng.shuffle(&mut shuffled.enums);
            rng.shuffle(&mut shuffled.schemas);
            for t in &mut shuffled.tables {
                rng.shuffle(&mut t.foreign_keys);
                rng.shuffle(&mut t.uniques);
                rng.shuffle(&mut t.indexes);
            }
            let got = generate(&shuffled).unwrap_or_else(|e| panic!("{name} round {round}: {e}"));
            assert_eq!(got.source, expected.source, "{name} round {round}");
        }
    }
}

// ---- hostile models ----------------------------------------------------------------------------------------------

fn garbage_name(rng: &mut Rng) -> String {
    let pool = [
        "",
        " ",
        "id",
        "a",
        "b",
        "q",
        "ñ",
        "🦀",
        "e\u{301}",
        "\u{202e}rtl",
        "\0",
        "\\",
        "\"",
        "\n",
        "Users",
        "users",
        "select",
        "public",
        "__proto__",
        "constructor",
        "sql_types",
        "rust_types",
        "x".repeat(63).leak(),
        "x".repeat(64).leak(),
        "ñ".repeat(32).leak(),
    ];
    let mut s = (*rng.pick(&pool)).to_owned();
    if rng.chance(3) {
        s.push_str(rng.pick(&pool));
    }
    s
}

fn garbage_type(rng: &mut Rng, depth: usize) -> SqlType {
    let n = |r: &mut Rng| [None, Some(0), Some(1), Some(7), Some(u32::MAX)][r.below(5)];
    match rng.below(11) {
        0 => SqlType::Numeric {
            precision: n(rng),
            scale: [None, Some(-1), Some(i32::MAX), Some(i32::MIN)][rng.below(4)],
        },
        1 => SqlType::Varchar(n(rng)),
        2 => SqlType::Char(n(rng)),
        3 => SqlType::Timestamp {
            precision: n(rng),
            with_time_zone: rng.chance(2),
        },
        4 => SqlType::Interval { precision: n(rng) },
        5 => SqlType::Enum(ObjectName::new(garbage_name(rng), garbage_name(rng))),
        6 => SqlType::Custom(garbage_name(rng)),
        7 => SqlType::Custom(
            [
                "a.b.c",
                "\"x\"\"y\".z[]",
                "((((",
                "))))",
                "[[[]]]",
                "int4(",
                "x(1)(2)",
                "\"",
                "\"\"",
                "\".\"",
                "public.",
                ".x",
                "e\u{301}[]",
                "integer[",
                "integer]",
            ][rng.below(15)]
            .to_owned(),
        ),
        8 if depth < 6 => garbage_type(rng, depth + 1).array(),
        9 => SqlType::Integer,
        _ => SqlType::Text,
    }
}

fn garbage_model(rng: &mut Rng) -> Model {
    let mut m = Model::new();
    for _ in 0..rng.below(3) {
        m = m.with_schema(garbage_name(rng));
    }
    let enum_schemas = ["public", "s", ""];
    for _ in 0..rng.below(4) {
        let labels: Vec<String> = (0..rng.below(5)).map(|_| garbage_name(rng)).collect();
        m = m.with_enum(Enum::new(
            ObjectName::new(*rng.pick(&enum_schemas), garbage_name(rng)),
            labels,
        ));
    }
    let tables: Vec<ObjectName> = (0..rng.below(6))
        .map(|_| ObjectName::new(*rng.pick(&enum_schemas), garbage_name(rng)))
        .collect();
    for name in &tables {
        let mut t = Table::new(name.clone());
        let cols: Vec<String> = (0..rng.below(6)).map(|_| garbage_name(rng)).collect();
        for c in &cols {
            let mut ty = garbage_type(rng, 0);
            if rng.chance(3) && !m.enums.is_empty() {
                ty = SqlType::Enum(m.enums[rng.below(m.enums.len())].name.clone());
            }
            let mut column = col(c, ty);
            if rng.chance(2) {
                column = column.not_null();
            }
            t = t.column(column);
        }
        let some_cols = |r: &mut Rng, cols: &[String]| -> Vec<String> {
            (0..r.below(3))
                .map(|_| {
                    if cols.is_empty() || r.chance(4) {
                        garbage_name(r)
                    } else {
                        cols[r.below(cols.len())].clone()
                    }
                })
                .collect()
        };
        if !rng.chance(4) {
            t = t.primary_key(PrimaryKey::new(some_cols(rng, &cols)));
        }
        for _ in 0..rng.below(3) {
            let target = rng.pick(&tables).clone();
            t = t.foreign_key(ForeignKey::new(
                some_cols(rng, &cols),
                target,
                some_cols(rng, &cols),
            ));
        }
        m = m.with_table(t);
    }
    if rng.chance(4) {
        m = m.with_object(SqlObject::new(
            public("f"),
            SqlObjectKind::Function,
            garbage_name(rng),
        ));
    }
    m
}

#[test]
fn hostile_models_never_panic_and_errors_explain_themselves() {
    let mut rng = Rng(0xD1E5_E1C1_7000_0004);
    let mut ok = 0;
    for i in 0..5_000 {
        let m = garbage_model(&mut rng);
        for opts in [enums_on(), enums_off()] {
            let first = std::panic::catch_unwind(|| m.schema_rs(&opts))
                .unwrap_or_else(|_| panic!("schema_rs panicked on #{i}: {m:#?}"));
            assert_eq!(first, m.schema_rs(&opts), "#{i} is not deterministic");
            match first {
                Ok(out) => {
                    ok += 1;
                    assert!(out.source.starts_with("// @generated"));
                    assert_eq!(
                        out.column_feature,
                        match out.max_columns {
                            0..=32 => ColumnCountFeature::Default32,
                            33..=64 => ColumnCountFeature::Columns64,
                            65.. => ColumnCountFeature::Columns128,
                        }
                    );
                }
                Err(e) => assert!(!e.to_string().trim().is_empty(), "#{i}: {e:?}"),
            }
        }
    }
    assert!(
        ok > 100,
        "the generator should also produce generable models ({ok})"
    );
}

#[test]
fn deep_arrays_and_big_models_are_fine() {
    let mut ty = SqlType::Integer;
    for _ in 0..10_000 {
        ty = ty.array();
    }
    let m = Model::new().with_table(table(public("t")).column(col("deep", ty)));
    let s = source(&m);
    assert!(
        s.contains("deep -> Nullable<Array<Nullable<Int4>>>,"),
        "{s}"
    );

    let mut m = Model::new();
    for t in 0..2_000 {
        let mut tb = wide(&format!("t{t:04}"), 20);
        if t > 0 {
            tb = tb.foreign_key(ForeignKey::new(
                ["c005"],
                public(&format!("t{:04}", t - 1)),
                ["id"],
            ));
        }
        m = m.with_table(tb);
    }
    let start = std::time::Instant::now();
    let out = generate(&m).unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(out.source.matches("diesel::table!").count(), 2_000);
    assert_eq!(out.source.matches("diesel::joinable!").count(), 1_999);
}

// ---- random valid models ------------------------------------------------------------------------------------------

const RANDOM_NAMES: &[&str] = &[
    "id",
    "a",
    "b",
    "user",
    "users",
    "Users",
    "posts",
    "ñandú",
    "🦀",
    "e\u{301}",
    "a b",
    "a-b",
    "2fa",
    "type",
    "match",
    "self",
    "Self",
    "crate",
    "table",
    "columns",
    "is_nullable",
    "__x",
    "_x",
    "x_",
    "with\"quote",
    "it's",
    "UPPER",
    "camelCase",
    "Mixed Case",
    "\u{202e}rtl",
    "sql_types",
    "rust_types",
    "created_at",
    "z",
];

const RANDOM_LABELS: &[&str] = &[
    "a",
    "b",
    "draft",
    "issued",
    "with space",
    "2fast",
    "it's",
    "a\"b",
    "q\"#w",
    "ñ",
    "Self",
    "match",
    "HTTPServer",
    "snake_case",
    "ABc",
    "x y z",
];

const RANDOM_SCHEMAS: &[&str] = &["billing", "Fancy Schema", "9s", "ñ", "type", "audit"];

fn random_long(rng: &mut Rng) -> String {
    let c = *rng.pick(&['x', 'y', 'ñ']);
    let mut s = String::new();
    while s.len() + c.len_utf8() <= 63 {
        s.push(c);
    }
    s
}

fn random_ident(rng: &mut Rng) -> String {
    if rng.chance(12) {
        random_long(rng)
    } else if rng.chance(3) {
        format!("{}_{}", rng.pick(RANDOM_NAMES), rng.below(100))
    } else {
        (*rng.pick(RANDOM_NAMES)).to_owned()
    }
}

fn random_scalar(rng: &mut Rng, enums: &[ObjectName]) -> SqlType {
    let p = |r: &mut Rng| [None, Some(0), Some(3), Some(6)][r.below(4)];
    match rng.below(26) {
        0 => SqlType::SmallInt,
        1 => SqlType::Integer,
        2 => SqlType::BigInt,
        3 => match rng.below(3) {
            0 => SqlType::Numeric {
                precision: None,
                scale: None,
            },
            _ => SqlType::Numeric {
                precision: Some(18),
                scale: [None, Some(0), Some(2)][rng.below(3)],
            },
        },
        4 => SqlType::Real,
        5 => SqlType::DoublePrecision,
        6 => SqlType::Boolean,
        8 => SqlType::Varchar([None, Some(1), Some(255)][rng.below(3)]),
        9 => SqlType::Char([None, Some(2)][rng.below(2)]),
        10 => SqlType::Uuid,
        11 => SqlType::Date,
        12 => SqlType::Time {
            precision: p(rng),
            with_time_zone: rng.chance(2),
        },
        13 => SqlType::Timestamp {
            precision: p(rng),
            with_time_zone: rng.chance(2),
        },
        14 => SqlType::Interval { precision: p(rng) },
        15 => SqlType::Bytea,
        16 => SqlType::Json,
        17 => SqlType::Jsonb,
        18 => SqlType::Inet,
        19 => SqlType::Cidr,
        20..=22 if !enums.is_empty() => SqlType::Enum(rng.pick(enums).clone()),
        23 => SqlType::Custom(
            (*rng.pick(&[
                "tsvector",
                "money",
                "macaddr",
                "int4range",
                "xml",
                "point",
                "oid",
                "integer",
            ]))
            .to_owned(),
        ),
        _ => SqlType::Text,
    }
}

/// A model `Model::validate` accepts, with primary keys, foreign keys of every shape and odd names.
fn random_model(rng: &mut Rng) -> Model {
    let mut m = Model::new();
    let mut schemas = vec!["public".to_owned()];
    for _ in 0..rng.below(3) {
        let s = if rng.chance(6) {
            random_long(rng)
        } else {
            (*rng.pick(RANDOM_SCHEMAS)).to_owned()
        };
        if !schemas.contains(&s) {
            m = m.with_schema(s.clone());
            schemas.push(s);
        }
    }
    let mut enums: Vec<ObjectName> = Vec::new();
    for _ in 0..rng.below(4) {
        // never 63 bytes nor a leading `_`: print-schema misreads those (`diff_enum_names_print_schema_misreads`),
        // and never a name that maps to `_` (`names_that_map_to_nothing_still_give_valid_identifiers`)
        let candidates: Vec<&str> = RANDOM_NAMES
            .iter()
            .copied()
            .filter(|n| !n.starts_with('_') && *n != "🦀")
            .collect();
        let name = ObjectName::new(
            rng.pick(&schemas).clone(),
            (*rng.pick(&candidates)).to_owned(),
        );
        if enums.contains(&name) {
            continue;
        }
        let mut labels: Vec<String> = Vec::new();
        for _ in 0..=rng.below(4) {
            let l = if rng.chance(10) {
                random_long(rng)
            } else {
                (*rng.pick(RANDOM_LABELS)).to_owned()
            };
            if !labels.contains(&l) {
                labels.push(l);
            }
        }
        m = m.with_enum(Enum::new(name.clone(), labels));
        enums.push(name);
    }
    // (name, primary key columns and their types)
    let mut made: Vec<(ObjectName, Vec<(String, SqlType)>)> = Vec::new();
    for _ in 0..=rng.below(7) {
        let name = ObjectName::new(rng.pick(&schemas).clone(), random_ident(rng));
        if made.iter().any(|(n, _)| *n == name) || enums.contains(&name) {
            continue;
        }
        let mut t = Table::new(name.clone());
        let mut used: Vec<String> = Vec::new();
        let fresh = |rng: &mut Rng, used: &mut Vec<String>| loop {
            let c = random_ident(rng);
            if !used.contains(&c) {
                used.push(c.clone());
                return c;
            }
        };
        let key_len = if rng.chance(4) { 2 } else { 1 };
        let mut key = Vec::new();
        for _ in 0..key_len {
            let c = fresh(rng, &mut used);
            let ty = (*rng.pick(&[
                SqlType::Integer,
                SqlType::BigInt,
                SqlType::Uuid,
                SqlType::Text,
            ]))
            .clone();
            key.push((c, ty));
        }
        // the key columns are declared somewhere among the others
        let mut columns: Vec<Column> = key
            .iter()
            .map(|(c, ty)| col(c, ty.clone()).not_null())
            .collect();
        for _ in 0..rng.below(8) {
            let mut ty = random_scalar(rng, &enums);
            if rng.chance(5) {
                ty = ty.array();
                if rng.chance(4) {
                    ty = ty.array();
                }
            }
            let mut column = col(&fresh(rng, &mut used), ty);
            if rng.chance(3) {
                column = column.not_null();
            }
            columns.push(column);
        }
        rng.shuffle(&mut columns);
        for c in columns {
            t = t.column(c);
        }
        t = t.primary_key(PrimaryKey::new(key.iter().map(|(c, _)| c.clone())));
        // foreign keys to earlier tables, itself, or (later) reciprocal
        let fk_count = rng.below(4);
        for _ in 0..fk_count {
            let target = if made.is_empty() || rng.chance(6) {
                (name.clone(), key.clone())
            } else {
                made[rng.below(made.len())].clone()
            };
            let mut cols = Vec::new();
            for (_, ty) in &target.1 {
                let c = fresh(rng, &mut used);
                let mut column = col(&c, ty.clone());
                if rng.chance(2) {
                    column = column.not_null();
                }
                t = t.column(column);
                cols.push(c);
            }
            t = t.foreign_key(ForeignKey::new(
                cols,
                target.0.clone(),
                target.1.iter().map(|(c, _)| c.clone()),
            ));
        }
        m = m.with_table(t);
        made.push((name, key));
    }
    // sometimes a key back from an earlier table to a later one (reciprocal pairs)
    if made.len() > 1 && rng.chance(2) {
        let (from, to) = (made[0].0.clone(), made[made.len() - 1].clone());
        let i = m.tables.iter().position(|t| t.name == from).unwrap();
        let mut t = m.tables[i].clone();
        let mut cols = Vec::new();
        for (k, (_, ty)) in to.1.iter().enumerate() {
            let c = format!("back_{k}");
            t = t.column(col(&c, ty.clone()));
            cols.push(c);
        }
        t = t.foreign_key(ForeignKey::new(
            cols,
            to.0.clone(),
            to.1.iter().map(|(c, _)| c.clone()),
        ));
        m.tables[i] = t;
    }
    if rng.chance(5) {
        m = m.with_table(
            Table::new(ObjectName::new(rng.pick(&schemas).clone(), "__meta"))
                .column(col("v", SqlType::Text)),
        );
    }
    m
}

#[test]
fn random_models_are_valid_and_mostly_generate() {
    let mut rng = Rng(0x0004_5EED);
    let (mut generated, mut documented) = (0, 0);
    for i in 0..2_000 {
        let m = random_model(&mut rng);
        assert_eq!(
            m.validate(),
            Ok(()),
            "#{i}: the generator must build valid models: {m:#?}"
        );
        match generate(&m) {
            Ok(_) => generated += 1,
            Err(
                SchemaRsError::ColumnNameClash { .. }
                | SchemaRsError::TableNameClash { .. }
                | SchemaRsError::TypeNameCollision { .. }
                | SchemaRsError::DuplicateVariant { .. }
                | SchemaRsError::InvalidName { .. }
                | SchemaRsError::ModuleNameClash { .. },
            ) => documented += 1,
            Err(e) => panic!("#{i}: a valid model with keys fails with {e:?}"),
        }
    }
    assert!(
        generated > 1_000,
        "generated {generated}, documented clashes {documented}"
    );
}

// ---- PostgreSQL + diesel print-schema (gated) ----------------------------------------------------------------------

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

struct Pg {
    container: String,
    port: String,
    diesel: PathBuf,
}

fn pg() -> Option<Pg> {
    let Some(container) = std::env::var("DIESEL_KIT_PG_CONTAINER")
        .ok()
        .filter(|c| !c.is_empty())
    else {
        eprintln!(
            "skipped: set DIESEL_KIT_PG_CONTAINER to a running postgres container (publishing 5432) for the \
             differential against diesel print-schema"
        );
        return None;
    };
    let diesel = std::env::var("DIESEL_KIT_DIESEL_CLI").map_or_else(
        |_| workspace().join("target/diesel-cli/bin/diesel"),
        PathBuf::from,
    );
    assert!(
        diesel.exists(),
        "diesel_cli 2.4 not found at {}",
        diesel.display()
    );
    let out = Command::new("docker")
        .args(["port", &container, "5432/tcp"])
        .output()
        .unwrap();
    let ports = String::from_utf8_lossy(&out.stdout);
    let port = ports
        .lines()
        .next()
        .and_then(|l| l.rsplit(':').next())
        .unwrap_or_else(|| panic!("{container} does not publish 5432"))
        .trim()
        .to_owned();
    Some(Pg {
        container,
        port,
        diesel,
    })
}

fn psql(container: &str, db: &str, sql: &str) -> Result<String, String> {
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            container,
            "psql",
            "-U",
            "postgres",
            "-d",
            db,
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
        .write_all(sql.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

fn q(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn qn(n: &ObjectName) -> String {
    format!("{}.{}", q(&n.schema), q(&n.name))
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn ty_sql(t: &SqlType) -> String {
    match t {
        SqlType::Enum(n) => qn(n),
        SqlType::Array(inner) => format!("{}[]", ty_sql(inner)),
        other => other.to_string(),
    }
}

/// The migration of `m`, written independently of the library.
fn ddl(m: &Model) -> String {
    let mut sql = String::new();
    let schemas: BTreeSet<&str> = m
        .schemas
        .iter()
        .map(String::as_str)
        .chain(m.tables.iter().map(|t| t.name.schema.as_str()))
        .chain(m.enums.iter().map(|e| e.name.schema.as_str()))
        .filter(|s| *s != "public")
        .collect();
    for s in schemas {
        let _ = writeln!(sql, "CREATE SCHEMA IF NOT EXISTS {};", q(s));
    }
    for e in &m.enums {
        let labels: Vec<String> = e.values.iter().map(|v| lit(v)).collect();
        let _ = writeln!(
            sql,
            "CREATE TYPE {} AS ENUM ({});",
            qn(&e.name),
            labels.join(", ")
        );
    }
    for t in &m.tables {
        let mut parts: Vec<String> = t
            .columns
            .iter()
            .map(|c| {
                format!(
                    "{} {}{}",
                    q(&c.name),
                    ty_sql(&c.ty),
                    if c.not_null { " NOT NULL" } else { "" }
                )
            })
            .collect();
        if let Some(pk) = &t.primary_key {
            let cols: Vec<String> = pk.columns.iter().map(|c| q(c)).collect();
            parts.push(format!(
                "CONSTRAINT {} PRIMARY KEY ({})",
                q(&pk.name),
                cols.join(", ")
            ));
        }
        for u in &t.uniques {
            let cols: Vec<String> = u.columns.iter().map(|c| q(c)).collect();
            parts.push(format!(
                "CONSTRAINT {} UNIQUE ({})",
                q(&u.name),
                cols.join(", ")
            ));
        }
        let _ = writeln!(sql, "CREATE TABLE {} ({});", qn(&t.name), parts.join(", "));
    }
    for t in &m.tables {
        for fk in &t.foreign_keys {
            let cols: Vec<String> = fk.columns.iter().map(|c| q(c)).collect();
            let refs: Vec<String> = fk.referenced_columns.iter().map(|c| q(c)).collect();
            let _ = writeln!(
                sql,
                "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({});",
                qn(&t.name),
                q(&fk.name),
                cols.join(", "),
                qn(&fk.references),
                refs.join(", ")
            );
        }
    }
    sql
}

static DB_SEQ: AtomicUsize = AtomicUsize::new(0);

/// A database migrated with `prelude` and the DDL of `m`; dropped on drop.
struct Db<'a> {
    pg: &'a Pg,
    name: String,
}

impl<'a> Db<'a> {
    fn new(pg: &'a Pg, prelude: &str, m: &Model) -> Result<Self, String> {
        let name = format!(
            "dk4_{}_{}",
            std::process::id(),
            DB_SEQ.fetch_add(1, Ordering::SeqCst)
        );
        psql(
            &pg.container,
            "postgres",
            &format!("CREATE DATABASE {name};"),
        )?;
        let db = Db { pg, name };
        psql(&pg.container, &db.name, &format!("{prelude}\n{}", ddl(m)))?;
        Ok(db)
    }

    fn print_schema(&self, schema: &str, rust_enums: bool) -> String {
        let dir = workspace().join("target/schema-rs-run");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cmd = Command::new(&self.pg.diesel);
        cmd.current_dir(&dir)
            .env_remove("DATABASE_URL")
            .arg("print-schema")
            .arg("--database-url")
            .arg(format!(
                "postgres://postgres:x@127.0.0.1:{}/{}",
                self.pg.port, self.name
            ));
        if schema != "public" {
            cmd.args(["--schema", schema]);
        }
        if !rust_enums {
            cmd.arg("--no-generate-rust-enum-types");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "print-schema --schema {schema} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// What the contract says `schema_rs` equals: the `public` run, then one run per other schema with visible
    /// tables (byte order), each without its header line.
    fn reference(&self, m: &Model, rust_enums: bool) -> String {
        const HEADER: &str = "// @generated automatically by Diesel CLI.\n";
        let visible: BTreeSet<&str> = m
            .tables
            .iter()
            .filter(|t| !t.name.name.starts_with("__"))
            .map(|t| t.name.schema.as_str())
            .collect();
        let mut out = HEADER.to_owned();
        let order = visible
            .contains("public")
            .then_some("public")
            .into_iter()
            .chain(visible.iter().copied().filter(|s| *s != "public"));
        for s in order {
            let run = self.print_schema(s, rust_enums);
            out.push_str(
                run.strip_prefix(HEADER)
                    .unwrap_or_else(|| panic!("no header in {run}")),
            );
        }
        out
    }
}

impl Drop for Db<'_> {
    fn drop(&mut self) {
        let _ = psql(
            &self.pg.container,
            "postgres",
            &format!("DROP DATABASE IF EXISTS {} WITH (FORCE);", self.name),
        );
    }
}

/// The first differing line, with context, and both files written under `target/schema-rs-diff/<name>.{ref,kit}.rs`.
fn compare(name: &str, reference: &str, ours: &str) -> Result<(), String> {
    // documented difference: bidirectional controls are escaped (`\u{202e}`) because rustc denies them in literals
    let escaped: String = reference
        .chars()
        .map(|c| match c {
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => format!("\\u{{{:x}}}", c as u32),
            c => c.to_string(),
        })
        .collect();
    let reference = escaped.as_str();
    if reference == ours {
        return Ok(());
    }
    let dir = workspace().join("target/schema-rs-diff");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.ref.rs")), reference).unwrap();
    std::fs::write(dir.join(format!("{name}.kit.rs")), ours).unwrap();
    let (r, o): (Vec<&str>, Vec<&str>) = (reference.lines().collect(), ours.lines().collect());
    let at = r
        .iter()
        .zip(&o)
        .position(|(a, b)| a != b)
        .unwrap_or(r.len().min(o.len()));
    Err(format!(
        "{name}: differs from diesel print-schema at line {}:\n  print-schema: {:?}\n  schema_rs:    {:?}\n(files in {})",
        at + 1,
        r.get(at),
        o.get(at),
        dir.display()
    ))
}

/// `Ok` when `schema_rs` equals print-schema for `m`, with and without Rust enums.
fn differential(pg: &Pg, name: &str, prelude: &str, m: &Model) -> Result<(), String> {
    let db = Db::new(pg, prelude, m).map_err(|e| format!("{name}: migration failed: {e}"))?;
    let mut problems = Vec::new();
    for rust_enums in [true, false] {
        let opts = SchemaRsOptions::default().rust_enums(rust_enums);
        let ours = match m.schema_rs(&opts) {
            Ok(out) => out.source,
            Err(e) => {
                problems.push(format!("{name}: schema_rs failed: {e:?}"));
                continue;
            }
        };
        let reference = db.reference(m, rust_enums);
        if let Err(e) = compare(&format!("{name}.enums_{rust_enums}"), &reference, &ours) {
            problems.push(e);
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

fn diff_case(id: &str, name: &str, prelude: &str, m: &Model) {
    let Some(pg) = pg() else { return };
    known_failure(id, || {
        if let Err(e) = differential(&pg, name, prelude, m) {
            panic!("{e}");
        }
    });
}

#[test]
fn diff_all_types() {
    diff_case("schema_rs.diff.all_types", "all_types", "", &all_types());
}

#[test]
fn diff_custom_builtins() {
    diff_case(
        "schema_rs.diff.custom_builtins",
        "custom_builtins",
        "",
        &custom_builtins(),
    );
}

#[test]
fn diff_custom_spellings() {
    diff_case(
        "schema_rs.diff.custom_spellings",
        "custom_spellings",
        "",
        &custom_spellings(),
    );
}

#[test]
fn diff_custom_extensions() {
    let (m, prelude) = custom_extensions();
    diff_case(
        "schema_rs.diff.custom_extensions",
        "custom_extensions",
        prelude,
        &m,
    );
}

#[test]
fn diff_joinables() {
    diff_case("schema_rs.diff.joinables", "joinables", "", &joinables());
}

#[test]
fn diff_several_schemas() {
    diff_case(
        "schema_rs.diff.several_schemas",
        "several_schemas",
        "",
        &several_schemas(),
    );
}

#[test]
fn diff_odd_enums() {
    diff_case("schema_rs.diff.odd_enums", "odd_enums", "", &odd_enums());
}

#[test]
fn diff_odd_names() {
    diff_case("schema_rs.diff.odd_names", "odd_names", "", &odd_names());
}

#[test]
fn diff_composite_keys() {
    diff_case(
        "schema_rs.diff.composite_keys",
        "composite_keys",
        "",
        &composite_keys(),
    );
}

#[test]
fn diff_wide_89() {
    diff_case("schema_rs.diff.wide_89", "wide_89", "", &wide_89());
}

#[test]
fn diff_hidden_and_empty() {
    diff_case("schema_rs.diff.hidden", "hidden", "", &hidden());
    diff_case("schema_rs.diff.empty", "empty", "", &empty());
    diff_case(
        "schema_rs.diff.only_hidden",
        "only_hidden",
        "",
        &only_hidden(),
    );
    diff_case(
        "schema_rs.diff.only_other_schema",
        "only_other_schema",
        "",
        &only_other_schema(),
    );
}

/// Enum names print-schema reads wrong: a leading `_` (taken for an array, `udt_name` `_x`) and 63 bytes (the array
/// type's name is cut to `_` + 62 bytes and no longer found). Documented difference: `schema_rs` keeps the real names.
#[test]
fn diff_enum_names_print_schema_misreads() {
    // documented difference: print-schema reads `_x` as an array of `x`, and drops the array type of a 63-byte enum;
    // schema_rs keeps the correct names.
    let long = n63('x');
    let m = Model::new()
        .with_enum(Enum::new(public("_x"), ["a"]))
        .with_enum(Enum::new(public(&long), ["a"]))
        .with_table(
            table(public("t"))
                .column(col("u", SqlType::Enum(public("_x"))))
                .column(col("l", SqlType::Enum(public(&long)).array())),
        );
    let s = source(&m);
    assert!(s.contains("postgres_type(name = \"_x\")"), "{s}");
    assert!(s.contains("u -> Nullable<X>,"), "{s}");
    // the 63-byte enum keeps its full name and the column stays an array of it
    let rust = format!("X{}", "x".repeat(62));
    assert!(s.contains(&format!("name = \"{long}\"")), "{s}");
    assert!(s.contains(&format!("pub struct {rust};")), "{s}");
    assert!(
        s.contains(&format!("l -> Nullable<Array<Nullable<{rust}>>>,")),
        "{s}"
    );
    assert_eq!(s.matches("#[diesel(enum_type)]").count(), 2, "{s}");
    // and print-schema is still the one that misreads them (so the difference stays documented, not hidden)
    if let Some(pg) = pg() {
        let db = Db::new(&pg, "", &m).unwrap();
        let reference = db.reference(&m, true);
        assert!(
            reference.contains("u -> Nullable<Array<Nullable<X>>>,"),
            "{reference}"
        );
    }
}

#[test]
fn diff_many_short_tables() {
    diff_case(
        "schema_rs.diff.many_short_tables",
        "many_short_tables",
        "",
        &many_short_tables(),
    );
}

#[test]
fn diff_saas() {
    diff_case("schema_rs.diff.saas", "saas", "", &saas());
}

#[test]
fn diff_random_models() {
    let Some(pg) = pg() else { return };
    let n: usize = std::env::var("DIESEL_KIT_RANDOM_SCHEMAS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let mut rng = Rng(0x0D1F_F000_0004);
    let mut failures = Vec::new();
    let mut compared = 0;
    for i in 0..n {
        let m = random_model(&mut rng);
        if generate(&m).is_err() {
            continue; // documented clashes: covered by `random_models_are_valid_and_mostly_generate`
        }
        compared += 1;
        if let Err(e) = differential(&pg, &format!("random_{i}"), "", &m) {
            failures.push(e);
        }
    }
    eprintln!(
        "random differential: {compared} models compared, {} differ",
        failures.len()
    );
    assert!(
        compared * 2 > n,
        "too few random models compared ({compared}/{n})"
    );
    known_failure("schema_rs.diff.random", || {
        assert!(
            failures.is_empty(),
            "{} of {compared} random models differ:\n{}",
            failures.len(),
            failures.join("\n")
        );
    });
}

// ---- compiles with Diesel 2.4 (gated) -------------------------------------------------------------------------------

fn compile_enabled() -> bool {
    let on = std::env::var("DIESEL_KIT_COMPILE").is_ok_and(|v| v == "1");
    if !on {
        eprintln!(
            "skipped: set DIESEL_KIT_COMPILE=1 to compile the generated schema.rs against diesel 2.4"
        );
    }
    on
}

/// `cargo check` of a crate whose `lib.rs` is `modules` (`mod name { source }`), with `diesel` 2.4 and `features`.
/// One crate per feature set, so `diesel` is built once for each.
/// `#![recursion_limit]` of the scratch crate: tables of 65-128 columns need one (docs/schema-rs.md says 256).
const RL: Option<u32> = Some(512);

fn check(
    features: &[&str],
    recursion_limit: Option<u32>,
    modules: &[(String, String)],
) -> Result<(), String> {
    // the scratch crates are shared by the tests, which run in parallel
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tag = if features.is_empty() {
        "default".to_owned()
    } else {
        features.join("+")
    };
    let root = workspace().join("target/schema-rs-compile").join(&tag);
    std::fs::create_dir_all(root.join("src")).unwrap();
    let feats: String = features.iter().map(|f| format!(", {f:?}")).collect();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"schema-rs-check\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n\
             [dependencies]\ndiesel = {{ version = \"=2.4.0\", features = \
             [\"postgres_backend\"{feats}] }}\n\n[workspace]\n"
        ),
    )
    .unwrap();
    let mut lib = String::from(
        "#![allow(non_snake_case, non_camel_case_types, unused_imports, dead_code)]\n",
    );
    if let Some(n) = recursion_limit {
        let _ = writeln!(lib, "#![recursion_limit = \"{n}\"]");
    }
    for (name, src) in modules {
        let _ = writeln!(lib, "pub mod {name} {{\n{src}}}");
    }
    std::fs::write(root.join("src/lib.rs"), lib).unwrap();
    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(["check", "--quiet", "--manifest-path"])
        .arg(root.join("Cargo.toml"));
    let out = cmd.output().unwrap();
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first: String = stderr
            .lines()
            .filter(|l| l.starts_with("error"))
            .take(5)
            .collect::<Vec<_>>()
            .join("\n");
        Err(format!("{first}\n(crate in {})", root.display()))
    }
}

fn module(name: &str, m: &Model, opts: &SchemaRsOptions) -> (String, String) {
    let out = m
        .schema_rs(opts)
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
    (name.to_owned(), out.source)
}

/// The modules that do not compile, one `cargo check` per module once the whole crate fails.
fn culprits(features: &[&str], modules: &[(String, String)]) -> Vec<String> {
    if check(features, RL, modules).is_ok() {
        return Vec::new();
    }
    modules
        .iter()
        .filter_map(|m| {
            check(features, RL, std::slice::from_ref(m))
                .err()
                .map(|e| format!("{}: {e}", m.0))
        })
        .collect()
}

#[test]
fn compiles_the_named_models_with_diesel_2_4() {
    if !compile_enabled() {
        return;
    }
    // every named case, with and without Rust enums, in one crate (128-column-tables)
    let mut modules = Vec::new();
    for (name, m) in cases() {
        modules.push(module(&format!("{name}_enums"), &m, &enums_on()));
        modules.push(module(&format!("{name}_plain"), &m, &enums_off()));
    }
    let bad = culprits(&["128-column-tables"], &modules);
    assert!(
        bad.is_empty(),
        "the generated schema.rs does not compile:\n{}",
        bad.join("\n")
    );
}

#[test]
fn compiles_random_models_with_diesel_2_4() {
    if !compile_enabled() {
        return;
    }
    let mut rng = Rng(0x0C0F_FEE4);
    let mut modules = Vec::new();
    let mut i = 0;
    while modules.len() < 40 {
        let m = random_model(&mut rng);
        if generate(&m).is_ok() {
            modules.push(module(&format!("random_{i}"), &m, &enums_on()));
        }
        i += 1;
    }
    let bad = culprits(&["128-column-tables"], &modules);
    known_failure("schema_rs.compile.random", || {
        assert!(
            bad.is_empty(),
            "{} of {} random models generate without error but do not compile:\n{}",
            bad.len(),
            modules.len(),
            bad.join("\n")
        );
    });
}

/// `Ok` when `m` is refused with an error (as good as compiling) or its output compiles.
fn compiles_or_is_refused(what: &str, m: &Model) {
    if let Ok(out) = generate(m)
        && let Err(e) = check(&[], RL, &[("m".to_owned(), out.source.clone())])
    {
        panic!(
            "{what}: generated without error but does not compile: {e}\n{}",
            out.source
        );
    }
}

#[test]
fn hostile_names_compile_or_are_refused() {
    if !compile_enabled() {
        return;
    }
    // Names the contract does not list as errors but whose output print-schema-style does not compile.
    let mood = || Model::new().with_enum(Enum::new(public("mood"), ["a"]));
    let mood_col = || col("m", SqlType::Enum(public("mood")));
    known_failure("schema_rs.compile.schemas_with_one_module_name", || {
        compiles_or_is_refused(
            "two schemas whose module names are equal (`a b`, `a_b`)",
            &Model::new()
                .with_table(table(on("a b", "t")))
                .with_table(table(on("a_b", "u"))),
        );
    });
    known_failure("schema_rs.compile.schema_named_sql_types", || {
        compiles_or_is_refused(
            "a schema named `sql_types` next to public custom types",
            &mood()
                .with_table(table(public("t")).column(mood_col()))
                .with_table(table(on("sql_types", "u"))),
        );
    });
    known_failure("schema_rs.compile.public_table_named_like_a_schema", || {
        compiles_or_is_refused(
            "a public table named like another schema's module (`billing`, `ñ` and `🦀` -> `__`)",
            &Model::new()
                .with_table(table(public("billing")))
                .with_table(table(on("billing", "invoices"))),
        );
        compiles_or_is_refused(
            "a public table `🦀` and a schema `ñ`, both `__`",
            &Model::new()
                .with_table(table(public("🦀")))
                .with_table(table(on("ñ", "t"))),
        );
    });
    known_failure("schema_rs.compile.public_table_named_sql_types", || {
        compiles_or_is_refused(
            "a public table named `sql_types` next to custom types",
            &mood().with_table(table(public("sql_types")).column(mood_col())),
        );
    });
    known_failure("schema_rs.compile.column_named_like_a_used_type", || {
        compiles_or_is_refused(
            "a column `Mood` in a table that uses the type `Mood`",
            &mood().with_table(
                table(public("t"))
                    .column(mood_col())
                    .column(col("Mood", SqlType::Integer)),
            ),
        );
    });
    known_failure("schema_rs.compile.bidi_codepoints", || {
        compiles_or_is_refused(
            "a column name with U+202E (rustc denies bidi codepoints in literals)",
            &Model::new()
                .with_table(table(public("t")).column(col("\u{202e}rtl", SqlType::Integer))),
        );
        compiles_or_is_refused(
            "an enum label with U+202E",
            &Model::new()
                .with_enum(Enum::new(public("e"), ["\u{202e}rtl"]))
                .with_table(table(public("t")).column(col("e", SqlType::Enum(public("e"))))),
        );
    });
    known_failure("schema_rs.compile.non_ascii_type_name", || {
        compiles_or_is_refused(
            "an enum named `ñandú` (`pub struct Ñandú` with derive(SqlType))",
            &Model::new()
                .with_enum(Enum::new(public("ñandú"), ["a"]))
                .with_table(table(public("t")).column(col("e", SqlType::Enum(public("ñandú"))))),
        );
    });
    // these compile: the controls
    compiles_or_is_refused(
        "non-ASCII labels, tables and columns",
        &Model::new()
            .with_enum(Enum::new(public("e"), ["ñandú", "e\u{301}"]))
            .with_table(table(public("ñandú")).column(col("ñ", SqlType::Enum(public("e"))))),
    );
}

#[test]
fn column_feature_is_the_minimal_one() {
    if !compile_enabled() {
        return;
    }
    // (columns, feature set reported, the feature set just below it)
    for (n, below) in [
        (32usize, None),
        (33, Some(vec![])),
        (64, Some(vec![])),
        (65, Some(vec!["64-column-tables"])),
        (89, Some(vec!["64-column-tables"])),
        (128, Some(vec!["64-column-tables"])),
    ] {
        let m = Model::new()
            .with_table(wide("w", n))
            .with_table(table(public("small")));
        let out = generate(&m).unwrap();
        let src = vec![("m".to_owned(), out.source.clone())];
        let features: Vec<&str> = out.column_feature.cargo_feature().into_iter().collect();
        if let Err(e) = check(&features, RL, &src) {
            panic!("{n} columns: does not compile with the reported {features:?}: {e}");
        }
        if let Some(below) = below {
            assert!(
                check(&below, RL, &src).is_err(),
                "{n} columns: compiles with {below:?} already, so {features:?} is not minimal"
            );
        }
    }
}

#[test]
fn more_than_128_columns_are_refused() {
    // diesel 2.4.0 cannot build `custom-count-column-tables` (recursion limit in `impl_sql_type!`)
    let m = Model::new()
        .with_table(wide("w", 129))
        .with_table(table(public("small")));
    assert!(matches!(
        m.schema_rs(&SchemaRsOptions::default()),
        Err(SchemaRsError::TooManyColumns { columns: 129, .. })
    ));
}

// ---- errors added for names that cannot compile (docs/schema-rs.md, "Known differences") ---------------------------

fn mood() -> Model {
    Model::new().with_enum(Enum::new(public("mood"), ["a"]))
}

fn mood_col() -> Column {
    col("m", SqlType::Enum(public("mood")))
}

fn enum_table(e: &ObjectName) -> Table {
    table(public("t")).column(col("e", SqlType::Enum(e.clone())))
}

#[test]
fn more_than_128_columns_is_too_many_columns_with_fields() {
    for n in [129, 200, 1600] {
        let m = Model::new()
            .with_schema("s")
            .with_table(table(public("small")))
            .with_table({
                let mut t = wide("w", n);
                t.name = on("s", "w");
                t
            });
        assert_eq!(
            err(&m),
            SchemaRsError::TooManyColumns {
                table: on("s", "w"),
                columns: n
            }
        );
    }
    // 128 is fine, and a hidden table is never generated, so its width does not matter
    let m = Model::new().with_table(wide("w", 128));
    assert_eq!(
        generate(&m).unwrap().column_feature,
        ColumnCountFeature::Columns128
    );
    let m = Model::new()
        .with_table(wide("__w", 129))
        .with_table(table(public("t")));
    assert!(generate(&m).is_ok());
}

#[test]
fn labels_that_map_to_no_identifier_are_invalid_names() {
    for label in ["🦀", "-", "_", "--", " ", "🦀🦀"] {
        let m = Model::new()
            .with_enum(Enum::new(public("e"), ["ok", label]))
            .with_table(enum_table(&public("e")));
        match err(&m) {
            SchemaRsError::InvalidName { kind, name, reason } => {
                assert_eq!((kind, name.as_str()), ("enum variant", label));
                assert!(!reason.is_empty());
            }
            e => panic!("{label:?}: {e:?}"),
        }
        // without Rust enums no variant is emitted, so the label is fine
        let out = m.schema_rs(&enums_off());
        assert!(out.is_ok(), "{label:?}: {out:?}");
    }
    // non-ASCII labels that keep letters are fine
    let m = Model::new()
        .with_enum(Enum::new(public("e"), ["ñandú", "e\u{301}"]))
        .with_table(enum_table(&public("e")));
    assert!(generate(&m).is_ok(), "{:?}", generate(&m));
}

#[test]
fn type_names_that_map_to_no_ascii_identifier_are_invalid_names() {
    for name in ["🦀", "-", "_", "ñandú", "été", "日本"] {
        let e = public(name);
        let m = Model::new()
            .with_enum(Enum::new(e.clone(), ["a"]))
            .with_table(enum_table(&e));
        for opts in [enums_on(), enums_off()] {
            match m.schema_rs(&opts) {
                Err(SchemaRsError::InvalidName {
                    kind,
                    name: got,
                    reason,
                }) => {
                    assert_eq!((kind, got.as_str()), ("type", name));
                    assert!(!reason.is_empty());
                }
                other => panic!("{name:?}: {other:?}"),
            }
        }
    }
    // an unused enum with such a name is never generated
    let m = Model::new()
        .with_enum(Enum::new(public("🦀"), ["a"]))
        .with_table(table(public("t")));
    assert!(generate(&m).is_ok());
    // tables, columns and schemas that map to `_` get `__`, a valid identifier (`___` for a column named like its table)
    let m = Model::new()
        .with_table(table(public("🦀")).column(col("-", SqlType::Integer)))
        .with_table(table(on("s", "_")));
    let s = source(&m);
    assert!(s.contains("#[sql_name = \"🦀\"]\n    __ (id) {"), "{s}");
    assert!(
        s.contains("#[sql_name = \"-\"]\n        ___ -> Nullable<Int4>,"),
        "{s}"
    );
}

/// `ModuleNameClash` with its Rust name; `items` names both claimants.
fn module_clash(m: &Model, opts: &SchemaRsOptions, rust: &str, claimants: &[&str]) {
    match m.schema_rs(opts) {
        Err(SchemaRsError::ModuleNameClash { name, items }) => {
            assert_eq!(name, rust);
            assert_eq!(items.len(), claimants.len(), "{items:?}");
            for c in claimants {
                assert!(
                    items.iter().any(|i| i.contains(c)),
                    "{c:?} not in {items:?}"
                );
            }
        }
        other => panic!("expected ModuleNameClash `{rust}`, got {other:?}"),
    }
}

#[test]
fn items_of_one_module_with_one_name_are_module_name_clashes() {
    let on_ = enums_on();
    module_clash(
        &Model::new()
            .with_table(table(on("a b", "t")))
            .with_table(table(on("a_b", "u"))),
        &on_,
        "a_b",
        &["a b", "a_b"],
    );
    module_clash(
        &mood()
            .with_table(table(public("t")).column(mood_col()))
            .with_table(table(on("sql_types", "u"))),
        &on_,
        "sql_types",
        &["sql_types", "generated"],
    );
    module_clash(
        &mood()
            .with_table(table(public("t")).column(mood_col()))
            .with_table(table(on("rust_types", "u"))),
        &on_,
        "rust_types",
        &["rust_types", "generated"],
    );
    module_clash(
        &Model::new()
            .with_table(table(public("billing")))
            .with_table(table(on("billing", "invoices"))),
        &on_,
        "billing",
        &["public.billing", "schema billing"],
    );
    module_clash(
        &mood().with_table(table(public("sql_types")).column(mood_col())),
        &on_,
        "sql_types",
        &["public.sql_types", "generated"],
    );
    module_clash(
        &mood().with_table(table(public("rust_types")).column(mood_col())),
        &on_,
        "rust_types",
        &["public.rust_types", "generated"],
    );
    module_clash(
        &Model::new()
            .with_table(table(public("🦀")))
            .with_table(table(on("ñ", "t"))),
        &on_,
        "__",
        &["🦀", "ñ"],
    );
    // a schema's own `sql_types` clashes with a table of that schema
    module_clash(
        &Model::new()
            .with_enum(Enum::new(on("s", "st"), ["a"]))
            .with_table(table(on("s", "sql_types")).column(col("x", SqlType::Enum(on("s", "st"))))),
        &on_,
        "sql_types",
        &["sql_types", "generated"],
    );
}

#[test]
fn module_names_are_free_when_the_module_is_not_generated() {
    for m in [
        // no custom type, so no `sql_types` module
        Model::new().with_table(table(public("sql_types"))),
        Model::new()
            .with_table(table(public("t")))
            .with_table(table(on("sql_types", "u"))),
        // another schema's modules live inside `pub mod s`
        Model::new()
            .with_table(table(public("billing")))
            .with_table(table(on("s", "billing"))),
    ] {
        assert!(generate(&m).is_ok(), "{:?}", generate(&m));
    }
    // without Rust enums there is no `rust_types` module
    let m = mood().with_table(table(public("rust_types")).column(mood_col()));
    assert!(m.schema_rs(&enums_off()).is_ok());
    let m = mood()
        .with_table(table(public("t")).column(mood_col()))
        .with_table(table(on("rust_types", "u")));
    assert!(m.schema_rs(&enums_off()).is_ok());
}

#[test]
fn a_column_named_like_a_type_of_its_table_is_a_column_name_clash() {
    let m = mood().with_table(
        table(public("t"))
            .column(mood_col())
            .column(col("Mood", SqlType::Integer)),
    );
    match err(&m) {
        SchemaRsError::ColumnNameClash {
            table,
            columns,
            reason,
        } => {
            assert_eq!(table, public("t"));
            assert!(columns.contains(&"Mood".to_owned()), "{columns:?}");
            assert!(!reason.is_empty());
        }
        e => panic!("{e:?}"),
    }
    // also with a custom type and in an array
    let m = Model::new().with_table(
        table(public("t"))
            .column(col("v", SqlType::Custom("tsvector".into()).array()))
            .column(col("Tsvector", SqlType::Text)),
    );
    assert!(
        matches!(err(&m), SchemaRsError::ColumnNameClash { ref columns, .. } if columns.contains(&"Tsvector".to_owned()))
    );
    // the type used by another table only is fine
    let m = mood()
        .with_table(table(public("t")).column(mood_col()))
        .with_table(table(public("u")).column(col("Mood", SqlType::Integer)));
    assert!(generate(&m).is_ok(), "{:?}", generate(&m));
}

#[test]
fn bidi_codepoints_are_escaped_and_never_in_raw_strings() {
    for c in [
        '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}',
        '\u{2068}', '\u{2069}',
    ] {
        let label = format!("a\"{c}#b");
        let m = Model::new()
            .with_schema(format!("s{c}"))
            .with_enum(Enum::new(public(&format!("e{c}")), [label.as_str()]))
            .with_table(
                table(public(&format!("t{c}")))
                    .column(col(
                        &format!("c{c}"),
                        SqlType::Enum(public(&format!("e{c}"))),
                    ))
                    .column(col(&format!("q\"{c}"), SqlType::Integer)),
            )
            .with_table(table(on(&format!("s{c}"), "u")));
        let s = source(&m);
        assert!(!s.contains(c), "{c:?} written raw:\n{s}");
        let esc = format!("\\u{{{:x}}}", c as u32);
        assert!(s.contains(&esc), "{c:?} not escaped:\n{s}");
        for line in s.lines().filter(|l| l.contains(&esc)) {
            // an escape inside `r#".."#` would be a literal backslash
            assert!(
                !line.contains("r#\"") && !line.contains("r\""),
                "escape inside a raw string: {line}"
            );
        }
    }
}

#[test]
fn table_macro_names_are_column_name_clashes_with_fields() {
    for name in [
        "q",
        "star",
        "diesel",
        "dsl",
        "all_columns",
        "SqlType",
        "AllColumns",
        "BoxedQuery",
        "BoxedCloneQuery",
    ] {
        for opts in [enums_on(), enums_off()] {
            let m = Model::new().with_table(table(on("s", "t")).column(col(name, SqlType::Text)));
            match m.schema_rs(&opts) {
                Err(SchemaRsError::ColumnNameClash {
                    table,
                    columns,
                    reason,
                }) => {
                    assert_eq!(table, on("s", "t"));
                    assert_eq!(columns, vec![name.to_owned()]);
                    assert!(!reason.is_empty());
                }
                other => panic!("{name}: {other:?}"),
            }
        }
    }
    // names that only look alike are fine: case, a suffix, `table`/`columns` (renamed with `_`)
    let m = Model::new().with_table(
        table(public("t"))
            .column(col("Q", SqlType::Text))
            .column(col("stars", SqlType::Text))
            .column(col("table", SqlType::Text))
            .column(col("columns", SqlType::Text)),
    );
    assert!(generate(&m).is_ok(), "{:?}", generate(&m));
}

#[test]
fn recursion_limit_256_is_needed_and_enough_for_128_columns() {
    if !compile_enabled() {
        return;
    }
    let m = Model::new().with_table(wide("w", 128));
    let src = [("m".to_owned(), source(&m))];
    assert!(
        check(&["128-column-tables"], None, &src).is_err(),
        "128 columns compile without #![recursion_limit]: the docs ask for more than needed"
    );
    if let Err(e) = check(&["128-column-tables"], Some(256), &src) {
        panic!("docs/schema-rs.md: 256 is enough for 128 columns, but: {e}");
    }
}

#[test]
fn refused_names_have_compiling_neighbours() {
    if !compile_enabled() {
        return;
    }
    // the escaped bidi names, `__` tables/columns, non-ASCII labels and tables compile
    let m = Model::new()
        .with_enum(Enum::new(public("e"), ["ñandú", "a\"\u{202e}#"]))
        .with_table(
            table(public("🦀"))
                .column(col("-", SqlType::Integer))
                .column(col("x\u{2066}", SqlType::Enum(public("e")))),
        )
        .with_table(table(public("ñandú")))
        .with_table(table(on("s", "_")));
    for opts in [enums_on(), enums_off()] {
        let out = m.schema_rs(&opts).unwrap();
        if let Err(e) = check(&[], RL, &[("m".to_owned(), out.source.clone())]) {
            panic!("does not compile: {e}\n{}", out.source);
        }
    }
}
