//! `Model::validate()`: every documented check, with kind, location and message, and every problem returned at once.
//! Models are built with the public builders, so these are also the cases the macro cannot catch.
#![allow(clippy::unwrap_used, clippy::too_many_lines, reason = "tests")]

mod common;

use common::known_failure;
use diesel_kit::model::{
    Check, Column, Enum, ForeignKey, IdentityKind, Index, IndexColumn, Model, ObjectName,
    PrimaryKey, Sequence, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::{ValidationError, ValidationErrorKind as K};

fn public(name: &str) -> ObjectName {
    ObjectName::public(name)
}

fn errors(model: &Model) -> Vec<ValidationError> {
    model.validate().err().unwrap_or_default()
}

/// A valid one-column table.
fn table(name: &str) -> Table {
    Table::new(public(name))
        .column(Column::new("id", SqlType::BigInt).not_null())
        .primary_key(PrimaryKey::new(["id"]))
}

fn one(t: Table) -> Model {
    Model::new().with_table(t)
}

/// Asserts the model fails with exactly these `(kind, location)` pairs (in any order) and returns the errors.
#[track_caller]
fn expect(model: &Model, wanted: &[(K, &str)]) -> Vec<ValidationError> {
    let errs = errors(model);
    let mut got: Vec<(K, String)> = errs.iter().map(|e| (e.kind, e.location.clone())).collect();
    let mut want: Vec<(K, String)> = wanted.iter().map(|(k, l)| (*k, (*l).to_owned())).collect();
    let key = |p: &(K, String)| format!("{:?} {}", p.0, p.1);
    got.sort_by_key(key);
    want.sort_by_key(key);
    assert_eq!(got, want, "all errors: {errs:#?}");
    for e in &errs {
        assert!(!e.message.trim().is_empty(), "empty message: {e:?}");
        assert_eq!(e.to_string(), format!("{}: {}", e.location, e.message));
    }
    errs
}

#[track_caller]
fn expect_ok(model: &Model) {
    assert_eq!(model.validate(), Ok(()));
}

// ---- happy path ------------------------------------------------------------------------------------------------

#[test]
fn empty_model_is_valid() {
    expect_ok(&Model::new());
}

// ---- schemas ---------------------------------------------------------------------------------------------------

#[test]
fn objects_in_undeclared_schemas_are_reported() {
    let s = |n: &str| ObjectName::new("ghost", n);
    let m = Model::new()
        .with_enum(Enum::new(s("e"), ["a"]))
        .with_sequence(Sequence::new(s("q")))
        .with_table(Table::new(s("t")).column(Column::new("id", SqlType::Integer)))
        .with_object(SqlObject::new(s("o"), SqlObjectKind::Other, "SELECT 1"));
    let errs = expect(
        &m,
        &[
            (K::UndeclaredSchema, "enum ghost.e"),
            (K::UndeclaredSchema, "sequence ghost.q"),
            (K::UndeclaredSchema, "table ghost.t"),
            (K::UndeclaredSchema, "object ghost.o"),
        ],
    );
    assert!(errs[0].message.contains("ghost"), "{errs:?}");
    expect_ok(&m.with_schema("ghost"));
}

#[test]
fn schema_declared_twice() {
    expect(
        &Model::new().with_schema("a").with_schema("a"),
        &[(K::DuplicateName, "schema a")],
    );
}

#[test]
fn declaring_public_is_rejected() {
    // Contract: `Model::schemas` holds "schemas other than `public`"; `CREATE SCHEMA public` fails ("already exists").
    known_failure("validate.public_schema_declared", || {
        assert!(Model::new().with_schema("public").validate().is_err());
    });
}

// ---- one namespace per schema -----------------------------------------------------------------------------------

#[test]
fn tables_enums_sequences_and_indexes_share_one_namespace_per_schema() {
    let m = Model::new()
        .with_table(table("x"))
        .with_enum(Enum::new(public("x"), ["a"]))
        .with_sequence(Sequence::new(public("x")))
        .with_table(table("y").index(Index::new("x", [IndexColumn::column("id")])));
    let errs = expect(
        &m,
        &[
            (K::DuplicateName, "table public.x"),
            (K::DuplicateName, "sequence public.x"),
            (K::DuplicateName, "index `x` of table public.y"),
        ],
    );
    assert!(
        errs.iter().all(|e| e.message.contains("public.x")),
        "{errs:?}"
    );
}

#[test]
fn constraint_backed_indexes_collide_with_relations_and_each_other() {
    // `a_pkey` (default name of a's key) is also requested as an index on b; `c_id_key` as a table.
    let m = Model::new()
        .with_table(table("a"))
        .with_table(table("b").index(Index::new("a_pkey", [IndexColumn::column("id")])))
        .with_table(table("c").unique(Unique::new(["id"])))
        .with_table(table("c_id_key"));
    expect(
        &m,
        &[
            (K::DuplicateName, "index `a_pkey` of table public.b"),
            (K::DuplicateName, "table public.c_id_key"),
        ],
    );
}

#[test]
fn same_names_in_different_schemas_do_not_collide() {
    let s = |n: &str| ObjectName::new("other", n);
    let m = Model::new()
        .with_schema("other")
        .with_table(table("t").index(Index::new("i", [IndexColumn::column("id")])))
        .with_table(
            Table::new(s("t"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .primary_key(PrimaryKey::new(["id"]))
                .index(Index::new("i", [IndexColumn::column("id")])),
        )
        .with_enum(Enum::new(s("e"), ["a"]))
        .with_enum(Enum::new(public("e"), ["a"]));
    expect_ok(&m);
}

#[test]
fn checks_and_foreign_keys_are_per_table_not_per_schema() {
    // PostgreSQL accepts the same CHECK / FOREIGN KEY name on two tables, and a CHECK named like an index.
    let m = Model::new()
        .with_table(table("p"))
        .with_table(
            table("a")
                .check(Check::new("c", "id > 0"))
                .index(Index::new("c", [IndexColumn::column("id")]))
                .foreign_key(ForeignKey::new(["id"], public("p"), ["id"]).named("f")),
        )
        .with_table(
            table("b")
                .check(Check::new("c", "id > 0"))
                .foreign_key(ForeignKey::new(["id"], public("p"), ["id"]).named("f")),
        );
    expect_ok(&m);
}

#[test]
fn check_and_foreign_key_sharing_a_name_in_one_table_is_rejected() {
    // PostgreSQL: constraint "x" for relation "t" already exists (all constraints of a table share names).
    known_failure("validate.constraint_names_per_table.check_vs_fk", || {
        let m = Model::new().with_table(table("p")).with_table(
            table("t")
                .check(Check::new("x", "id > 0"))
                .foreign_key(ForeignKey::new(["id"], public("p"), ["id"]).named("x")),
        );
        assert!(
            errors(&m).iter().any(|e| e.kind == K::DuplicateName),
            "{:?}",
            errors(&m)
        );
    });
}

#[test]
fn check_named_like_a_unique_or_primary_key_is_rejected() {
    // PostgreSQL: constraint "t_pkey" for relation "t" already exists.
    known_failure("validate.constraint_names_per_table.check_vs_key", || {
        let m = one(table("t").check(Check::new("t_pkey", "id > 0")));
        assert!(
            errors(&m).iter().any(|e| e.kind == K::DuplicateName),
            "{:?}",
            errors(&m)
        );
    });
}

#[test]
fn duplicates_inside_items() {
    let m = Model::new()
        .with_enum(Enum::new(public("e"), ["a", "b", "a"]))
        .with_table(
            table("t")
                .column(Column::new("id", SqlType::Text))
                .check(Check::new("c", "true"))
                .check(Check::new("c", "true"))
                .unique(Unique::new(["id", "id"]).named("u"))
                .foreign_key(ForeignKey::new(["id"], public("t"), ["id"]).named("f"))
                .foreign_key(ForeignKey::new(["id"], public("t"), ["id"]).named("f")),
        )
        .with_object(SqlObject::new(
            public("o"),
            SqlObjectKind::Other,
            "SELECT 1",
        ))
        .with_object(SqlObject::new(public("o"), SqlObjectKind::View, "SELECT 2"));
    let errs = expect(
        &m,
        &[
            (K::DuplicateName, "enum public.e"),
            (K::DuplicateName, "table public.t, column id"),
            (K::DuplicateName, "table public.t, check c"),
            (K::DuplicateName, "table public.t, unique u"),
            (K::DuplicateName, "table public.t, foreign key f"),
            (K::DuplicateName, "object public.o"),
        ],
    );
    assert!(
        errs.iter()
            .any(|e| e.location == "enum public.e" && e.message.contains("`a`")),
        "{errs:?}"
    );
}

#[test]
fn raw_objects_have_their_own_namespace() {
    // A raw object's name is an identity, not the SQL object's name: it may equal a table's name.
    let m = Model::new()
        .with_table(table("t"))
        .with_object(SqlObject::new(
            public("t"),
            SqlObjectKind::Trigger,
            "CREATE TRIGGER ...",
        ));
    expect_ok(&m);
}

// ---- identifiers -----------------------------------------------------------------------------------------------

/// A model that uses `name` everywhere a PostgreSQL identifier goes.
fn named_everything(name: &str) -> Model {
    Model::new()
        .with_schema(name)
        .with_enum(Enum::new(ObjectName::new(name, name), ["a"]))
        .with_sequence(Sequence::new(public(name)))
        .with_table(
            Table::new(ObjectName::new("public", name))
                .column(Column::new(name, SqlType::BigInt).not_null())
                .primary_key(PrimaryKey::new([name]).named(name))
                .check(Check::new(name, "true"))
                .foreign_key(ForeignKey::new([name], public(name), [name]).named(name)),
        )
}

#[test]
fn identifiers_of_exactly_63_bytes_are_accepted() {
    for name in [
        "a".repeat(63),
        format!("{}a", "ñ".repeat(31)), // 62 + 1 bytes, 32 characters
        format!("{}abc", "🦀".repeat(15)), // 60 + 3 bytes, 18 characters
        format!("{}éa", "e\u{301}".repeat(20)), // combining accents: 60 + 2 + 1 bytes
    ] {
        assert_eq!(name.len(), 63);
        let t = Table::new(public(&name)).column(Column::new(name.clone(), SqlType::Text));
        let m = Model::new()
            .with_schema(name.clone())
            .with_table(t.check(Check::new(name.clone(), "true")))
            .with_enum(Enum::new(
                ObjectName::new(name.clone(), name.clone()),
                ["a"],
            ))
            .with_object(SqlObject::new(
                public(&name),
                SqlObjectKind::Other,
                "SELECT 1",
            ));
        expect_ok(&m);
    }
}

#[test]
fn identifiers_over_63_bytes_are_rejected_counting_bytes_not_characters() {
    // 32 characters but 64 bytes: PostgreSQL truncates (NAMEDATALEN counts bytes).
    let long = "ñ".repeat(32);
    assert_eq!((long.chars().count(), long.len()), (32, 64));
    let m = named_everything(&long);
    let errs = errors(&m);
    let invalid: Vec<&str> = errs
        .iter()
        .filter(|e| e.kind == K::InvalidName)
        .map(|e| e.location.as_str())
        .collect();
    let l = &long;
    for wanted in [
        format!("schema {l}"),
        format!("enum {l}.{l}"),
        format!("sequence public.{l}"),
        format!("table public.{l}"),
        format!("table public.{l}, column {l}"),
        format!("table public.{l}, primary key {l}"),
        format!("table public.{l}, check {l}"),
        format!("table public.{l}, foreign key {l}"),
    ] {
        assert!(
            invalid.contains(&wanted.as_str()),
            "missing {wanted}; got {errs:#?}"
        );
    }
    let msg = &errs
        .iter()
        .find(|e| e.kind == K::InvalidName)
        .unwrap()
        .message;
    assert!(msg.contains("64 bytes"), "{msg}");
}

#[test]
fn identifiers_of_64_bytes_in_every_position() {
    let long = format!("{}x", "🦀".repeat(15) + "abc"); // 64 bytes
    assert_eq!(long.len(), 64);
    let m = Model::new()
        .with_table(
            table("t")
                .unique(Unique::new(["id"]).named(long.clone()))
                .index(Index::new(long.clone() + "i", [IndexColumn::column("id")])),
        )
        .with_object(SqlObject::new(
            public(&long),
            SqlObjectKind::Other,
            "SELECT 1",
        ));
    let errs = errors(&m);
    let at = |loc: String| {
        errs.iter()
            .any(|e| e.kind == K::InvalidName && e.location == loc)
    };
    assert!(at(format!("table public.t, unique {long}")), "{errs:#?}");
    assert!(at(format!("table public.t, index {long}i")), "{errs:#?}");
    assert!(at(format!("object public.{long}")), "{errs:#?}");
}

#[test]
fn empty_identifiers_are_rejected() {
    let m = Model::new()
        .with_schema("")
        .with_table(Table::new(public("")).column(Column::new("", SqlType::Text)))
        .with_table(
            table("t")
                .check(Check::new("", "true"))
                .index(Index::new("", [IndexColumn::column("id")])),
        );
    let errs = errors(&m);
    let locs: Vec<&str> = errs
        .iter()
        .filter(|e| e.kind == K::InvalidName)
        .map(|e| e.location.as_str())
        .collect();
    for wanted in [
        "schema ",
        "table public.",
        "table public., column ",
        "table public.t, check ",
        "table public.t, index ",
    ] {
        assert!(locs.contains(&wanted), "missing `{wanted}` in {errs:#?}");
    }
}

#[test]
fn enum_labels_over_63_bytes_are_rejected() {
    // PostgreSQL: invalid enum label ... Labels must be 63 bytes or less.
    known_failure("validate.enum_label_over_63_bytes", || {
        let m = Model::new().with_enum(Enum::new(public("e"), ["é".repeat(32)]));
        assert!(m.validate().is_err());
    });
}

#[test]
fn identifiers_with_nul_are_rejected() {
    // PostgreSQL identifiers cannot contain a zero byte; no SQL text can carry one.
    known_failure("validate.nul_in_identifier", || {
        let m = one(table("t").column(Column::new("a\0b", SqlType::Text)));
        assert!(m.validate().is_err());
    });
}

// ---- columns and types -----------------------------------------------------------------------------------------

#[test]
fn type_parameters_out_of_range() {
    let n = |p, s| SqlType::Numeric {
        precision: p,
        scale: s,
    };
    let ts = |p| SqlType::Timestamp {
        precision: Some(p),
        with_time_zone: true,
    };
    let bad = [
        n(Some(0), None),
        n(Some(1001), None),
        // PostgreSQL 15: NUMERIC scale must be between -1000 and 1000
        n(Some(1), Some(1001)),
        n(Some(1000), Some(1001)),
        n(Some(1), Some(i32::MAX)),
        n(Some(1), Some(i32::MIN)),
        n(Some(5), Some(-1001)),
        n(Some(1000), Some(-1001)),
        n(None, Some(2)),
        SqlType::Varchar(Some(0)),
        SqlType::Varchar(Some(10_485_761)),
        SqlType::Char(Some(0)),
        SqlType::Char(Some(u32::MAX)),
        SqlType::Time {
            precision: Some(7),
            with_time_zone: false,
        },
        ts(7),
        SqlType::Interval { precision: Some(7) },
        SqlType::Custom("   ".into()),
        SqlType::Varchar(Some(0)).array().array(),
    ];
    for ty in bad {
        let m = one(table("t").column(Column::new("c", ty.clone())));
        expect(&m, &[(K::InvalidType, "table public.t, column c")]);
    }
    let good = [
        n(Some(1), Some(0)),
        n(Some(1000), None),
        n(Some(1000), Some(1000)),
        // PostgreSQL 15+ accepts a negative scale down to -1000
        n(Some(5), Some(-2)),
        n(Some(1), Some(-1000)),
        n(Some(1000), Some(-1000)),
        SqlType::Varchar(Some(1)),
        SqlType::Varchar(Some(10_485_760)),
        SqlType::Char(Some(10_485_760)),
        ts(0),
        ts(6),
        SqlType::Interval { precision: Some(6) },
        SqlType::Varchar(None),
    ];
    for ty in good {
        expect_ok(&one(table("t").column(Column::new("c", ty))));
    }
    // PostgreSQL 15+ accepts a scale above the precision (numeric(5,6), numeric(1,1000)).
    known_failure("validate.numeric_scale_above_precision", || {
        for (p, s) in [(5, 6), (1, 1000), (999, 1000)] {
            expect_ok(&one(
                table("t").column(Column::new("c", n(Some(p), Some(s))))
            ));
        }
    });
}

#[test]
fn unknown_enum_anywhere_in_a_column_type() {
    let m = one(table("t")
        .column(Column::new("a", SqlType::Enum(public("nope"))))
        .column(Column::new(
            "b",
            SqlType::Enum(public("nope")).array().array(),
        )));
    expect(
        &m,
        &[
            (K::UnknownEnum, "table public.t, column a"),
            (K::UnknownEnum, "table public.t, column b"),
        ],
    );
    // An enum of the same name in another schema is a different enum.
    let m = Model::new()
        .with_schema("s")
        .with_enum(Enum::new(ObjectName::new("s", "nope"), ["a"]))
        .with_table(table("t").column(Column::new("a", SqlType::Enum(public("nope")))));
    expect(&m, &[(K::UnknownEnum, "table public.t, column a")]);
}

#[test]
fn conflicting_column_options() {
    let loc = "table public.t, column c";
    let cases = [
        Column::new("c", SqlType::Integer)
            .default_literal(1)
            .generated_always_as("2"),
        Column::new("c", SqlType::Integer)
            .default_sql("1")
            .identity(IdentityKind::Always),
        Column::new("c", SqlType::Integer)
            .generated_always_as("1")
            .identity(IdentityKind::ByDefault),
    ];
    for c in cases {
        expect(
            &one(table("t").column(c)),
            &[(K::ConflictingColumnOptions, loc)],
        );
    }
    for ty in [
        SqlType::Text,
        SqlType::Numeric {
            precision: None,
            scale: None,
        },
        SqlType::Integer.array(),
    ] {
        let c = Column::new("c", ty).identity(IdentityKind::Always);
        expect(
            &one(table("t").column(c)),
            &[(K::ConflictingColumnOptions, loc)],
        );
    }
    for ty in [SqlType::SmallInt, SqlType::Integer, SqlType::BigInt] {
        expect_ok(&one(
            table("t").column(Column::new("c", ty).identity(IdentityKind::ByDefault))
        ));
    }
    // all three at once: one error, not two
    let c = Column::new("c", SqlType::Integer)
        .default_literal(1)
        .generated_always_as("2")
        .identity(IdentityKind::Always);
    expect(
        &one(table("t").column(c)),
        &[(K::ConflictingColumnOptions, loc)],
    );
}

#[test]
fn empty_sql_text_is_reported() {
    let m = Model::new()
        .with_table(
            table("t")
                .column(Column::new("a", SqlType::Text).default_sql(" \n\t"))
                .column(Column::new("b", SqlType::Text).generated_always_as(""))
                .check(Check::new("c", "  "))
                .index(Index::new("i", [IndexColumn::expression(" ")]))
                .index(Index::new("j", [IndexColumn::column("id")]).where_clause("")),
        )
        .with_object(SqlObject::new(public("o"), SqlObjectKind::Other, "\n").drop_sql(" "));
    expect(
        &m,
        &[
            (K::Empty, "table public.t, column a"),
            (K::Empty, "table public.t, column b"),
            (K::Empty, "table public.t, check c"),
            (K::Empty, "table public.t, index i"),
            (K::Empty, "table public.t, index j"),
            (K::Empty, "object public.o"),
            (K::Empty, "object public.o"),
        ],
    );
}

#[test]
fn empty_lists_are_reported() {
    let none: [&str; 0] = [];
    let m = Model::new()
        .with_enum(Enum::new(public("e"), none))
        .with_table(Table::new(public("bare")))
        .with_table(
            Table::new(public("t"))
                .column(Column::new("id", SqlType::Integer))
                .primary_key(PrimaryKey::new(none))
                .unique(Unique::new(none).named("u"))
                .index(Index::new("i", []))
                .foreign_key(ForeignKey::new(none, public("t"), none).named("f")),
        );
    expect(
        &m,
        &[
            (K::Empty, "enum public.e"),
            (K::Empty, "table public.bare"),
            (K::Empty, "table public.t, primary key t_pkey"),
            (K::Empty, "table public.t, unique u"),
            (K::Empty, "table public.t, index i"),
            (K::Empty, "table public.t, foreign key f"),
        ],
    );
}

#[test]
fn enum_label_may_be_empty_string() {
    // PostgreSQL accepts `CREATE TYPE e AS ENUM ('')`.
    expect_ok(&Model::new().with_enum(Enum::new(public("e"), [""])));
}

// ---- keys ------------------------------------------------------------------------------------------------------

#[test]
fn nullable_primary_key_columns() {
    let m = one(Table::new(public("t"))
        .column(Column::new("a", SqlType::Integer))
        .column(Column::new("b", SqlType::Integer).not_null())
        .column(Column::new("c", SqlType::Integer))
        .primary_key(PrimaryKey::new(["a", "b", "c"])));
    let errs = expect(
        &m,
        &[
            (K::NullablePrimaryKey, "table public.t, primary key t_pkey"),
            (K::NullablePrimaryKey, "table public.t, primary key t_pkey"),
        ],
    );
    assert!(
        errs[0].message.contains("`a`") && errs[1].message.contains("`c`"),
        "{errs:?}"
    );
}

#[test]
fn unknown_columns_in_keys_indexes_and_includes() {
    let m = Model::new().with_table(table("p")).with_table(
        table("t")
            .unique(Unique::new(["ghost"]).named("u"))
            .index(Index::new("i", [IndexColumn::column("ghost")]).include(["ghost2"]))
            .foreign_key(ForeignKey::new(["ghost"], public("p"), ["nope"]).named("f")),
    );
    let errs = expect(
        &m,
        &[
            (K::UnknownColumn, "table public.t, unique u"),
            (K::UnknownColumn, "table public.t, index i"),
            (K::UnknownColumn, "table public.t, index i"),
            (K::UnknownColumn, "table public.t, foreign key f"),
            (K::UnknownColumn, "table public.t, foreign key f"),
        ],
    );
    assert!(
        errs.iter()
            .any(|e| e.message.contains("`nope`") && e.message.contains("public.p")),
        "{errs:?}"
    );
    let pk = one(Table::new(public("t"))
        .column(Column::new("a", SqlType::Integer))
        .primary_key(PrimaryKey::new(["z"])));
    expect(
        &pk,
        &[(K::UnknownColumn, "table public.t, primary key t_pkey")],
    );
}

#[test]
fn foreign_key_to_a_missing_table() {
    let m = one(table("t")
        .foreign_key(ForeignKey::new(["id"], ObjectName::new("x", "gone"), ["id"]).named("f")));
    let errs = expect(&m, &[(K::UnknownTable, "table public.t, foreign key f")]);
    assert!(errs[0].message.contains("x.gone"), "{errs:?}");
}

#[test]
fn foreign_key_column_counts_must_match() {
    let m = Model::new().with_table(table("p")).with_table(
        table("t")
            .column(Column::new("b", SqlType::BigInt))
            .foreign_key(ForeignKey::new(["id", "b"], public("p"), ["id"]).named("f")),
    );
    let errs = expect(
        &m,
        &[(K::InvalidForeignKey, "table public.t, foreign key f")],
    );
    assert!(
        errs[0].message.contains("2 column(s) reference 1"),
        "{errs:?}"
    );
}

/// A parent table with a composite unique target in several shapes.
fn parent() -> Table {
    Table::new(public("p"))
        .column(Column::new("a", SqlType::Integer).not_null())
        .column(Column::new("b", SqlType::Integer).not_null())
        .column(Column::new("c", SqlType::Integer))
        .column(Column::new("d", SqlType::Integer))
        .column(Column::new("e", SqlType::Integer))
        .primary_key(PrimaryKey::new(["a", "b"]))
        .unique(Unique::new(["c"]))
        .index(Index::new("p_d_uq", [IndexColumn::column("d")]).unique())
        .index(
            Index::new("p_e_partial", [IndexColumn::column("e")])
                .unique()
                .where_clause("e > 0"),
        )
        .index(Index::new("p_expr", [IndexColumn::expression("lower(e::text)")]).unique())
        .index(Index::new("p_e_plain", [IndexColumn::column("e")]))
}

fn child_fk(cols: &[&str], refs: &[&str]) -> Model {
    let mut t = Table::new(public("c"));
    for c in cols {
        t = t.column(Column::new(*c, SqlType::Integer));
    }
    Model::new().with_table(parent()).with_table(t.foreign_key(
        ForeignKey::new(cols.iter().copied(), public("p"), refs.iter().copied()).named("f"),
    ))
}

#[test]
fn foreign_keys_must_reference_a_unique_key() {
    // accepted: primary key (in either order, as PostgreSQL does), unique constraint, plain unique index
    expect_ok(&child_fk(&["x", "y"], &["a", "b"]));
    expect_ok(&child_fk(&["x", "y"], &["b", "a"]));
    expect_ok(&child_fk(&["x"], &["c"]));
    expect_ok(&child_fk(&["x"], &["d"]));
    // rejected: part of a key, a partial unique index, a non-unique index, a superset
    for refs in [&["a"][..], &["e"], &["a", "c"], &["a", "b", "c"][..]] {
        let cols: Vec<&str> = ["x", "y", "z"][..refs.len()].to_vec();
        expect(
            &child_fk(&cols, refs),
            &[(K::InvalidForeignKey, "table public.c, foreign key f")],
        );
    }
}

#[test]
fn foreign_key_column_types_must_be_compatible() {
    // PostgreSQL: Key columns "x" and "id" are of incompatible types: integer and uuid.
    known_failure("validate.fk_incompatible_types", || {
        let m = Model::new()
            .with_table(
                Table::new(public("p"))
                    .column(Column::new("id", SqlType::Uuid).not_null())
                    .primary_key(PrimaryKey::new(["id"])),
            )
            .with_table(
                Table::new(public("c"))
                    .column(Column::new("x", SqlType::Integer))
                    .foreign_key(ForeignKey::new(["x"], public("p"), ["id"])),
            );
        assert!(
            errors(&m).iter().any(|e| e.kind == K::InvalidForeignKey),
            "{:?}",
            errors(&m)
        );
    });
}

#[test]
fn foreign_key_across_schemas_and_to_itself() {
    let m = Model::new()
        .with_schema("s")
        .with_table(
            Table::new(ObjectName::new("s", "p"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table(
            table("t")
                .column(Column::new("parent_id", SqlType::BigInt))
                .column(Column::new("p_id", SqlType::BigInt))
                .foreign_key(ForeignKey::new(["parent_id"], public("t"), ["id"]))
                .foreign_key(ForeignKey::new(["p_id"], ObjectName::new("s", "p"), ["id"])),
        );
    expect_ok(&m);
}

// ---- defaults ----------------------------------------------------------------------------------------------------

#[test]
fn enum_default_must_be_one_of_the_labels() {
    // PostgreSQL: invalid input value for enum st: "bogus" (at CREATE TABLE).
    known_failure("validate.enum_default_not_a_label", || {
        let m = Model::new()
            .with_enum(Enum::new(public("st"), ["draft"]))
            .with_table(
                table("t")
                    .column(Column::new("s", SqlType::Enum(public("st"))).default_literal("bogus")),
            );
        assert!(m.validate().is_err());
    });
}

#[test]
fn literal_default_must_fit_the_column_type() {
    // PostgreSQL: invalid input syntax for type integer: "abc" (at CREATE TABLE).
    known_failure("validate.literal_default_wrong_type", || {
        let m = one(table("t").column(Column::new("n", SqlType::Integer).default_literal("abc")));
        assert!(m.validate().is_err());
    });
}

// ---- sequences ---------------------------------------------------------------------------------------------------

#[test]
fn impossible_sequences_are_rejected() {
    // PostgreSQL rejects each of these at CREATE SEQUENCE.
    let q = || Sequence::new(public("q"));
    let cases = [
        ("increment_zero", q().increment(0)),
        ("min_above_max", q().min_value(10).max_value(1)),
        ("start_above_max", q().start(100).max_value(10)),
        ("start_below_min", q().start(1).min_value(5)),
        ("cache_zero", q().cache(0)),
        ("cache_negative", q().cache(-1)),
        // MINVALUE (x) must be less than MAXVALUE (x)
        ("min_equals_max", q().min_value(5).max_value(5)),
        ("min_equals_default_max", q().min_value(i64::MAX)),
        (
            "max_equals_default_min_descending",
            q().increment(-1).max_value(i64::MIN),
        ),
        // defaults follow the direction: ascending MINVALUE 1, descending MAXVALUE -1
        ("max_below_default_min", q().max_value(-5)),
        (
            "min_above_default_max_descending",
            q().increment(-1).min_value(5),
        ),
        (
            "start_above_default_max_descending",
            q().increment(-1).start(0),
        ),
    ];
    for (id, s) in cases {
        known_failure(&format!("validate.sequence.{id}"), || {
            assert!(Model::new().with_sequence(s).validate().is_err());
        });
    }
    expect_ok(&Model::new().with_sequence(q().min_value(i64::MAX - 1)));
    expect_ok(
        &Model::new().with_sequence(
            q().start(5)
                .min_value(4)
                .max_value(5)
                .cache(1)
                .increment(-1)
                .cycle(),
        ),
    );
}

// ---- renames -----------------------------------------------------------------------------------------------------

#[test]
fn renamed_from_the_current_name() {
    let m = Model::new()
        .with_enum(Enum::new(public("e"), ["a"]).renamed_from("e"))
        .with_table(
            table("t")
                .renamed_from("t")
                .column(Column::new("c", SqlType::Text).renamed_from("c")),
        );
    expect(
        &m,
        &[
            (K::InvalidRename, "enum public.e"),
            (K::InvalidRename, "table public.t"),
            (K::InvalidRename, "table public.t, column c"),
        ],
    );
}

#[test]
fn column_renames_that_clash() {
    let m = one(table("t")
        .column(Column::new("a", SqlType::Text).renamed_from("id"))
        .column(Column::new("b", SqlType::Text).renamed_from("old"))
        .column(Column::new("c", SqlType::Text).renamed_from("old")));
    expect(
        &m,
        &[
            (K::InvalidRename, "table public.t, column a"),
            (K::InvalidRename, "table public.t, column c"),
        ],
    );
}

#[test]
fn table_renamed_from_a_name_another_table_uses() {
    // ValidationErrorKind::InvalidRename: "`renamed_from` points at the current name or at a name another item uses".
    known_failure("validate.rename.table_from_existing_table", || {
        let m = Model::new()
            .with_table(table("a"))
            .with_table(table("b").renamed_from("a"));
        assert!(
            errors(&m).iter().any(|e| e.kind == K::InvalidRename),
            "{:?}",
            errors(&m)
        );
    });
}

#[test]
fn enum_renamed_from_a_name_another_enum_uses() {
    known_failure("validate.rename.enum_from_existing_enum", || {
        let m = Model::new()
            .with_enum(Enum::new(public("a"), ["x"]))
            .with_enum(Enum::new(public("b"), ["x"]).renamed_from("a"));
        assert!(
            errors(&m).iter().any(|e| e.kind == K::InvalidRename),
            "{:?}",
            errors(&m)
        );
    });
}

#[test]
fn two_tables_renamed_from_the_same_name() {
    // The column-level rule ("`old` is renamed twice") applied to tables: one old table cannot become two.
    known_failure("validate.rename.two_tables_from_one", || {
        let m = Model::new()
            .with_table(table("a").renamed_from("old"))
            .with_table(table("b").renamed_from("old"));
        assert!(
            errors(&m).iter().any(|e| e.kind == K::InvalidRename),
            "{:?}",
            errors(&m)
        );
    });
}

// ---- raw objects -------------------------------------------------------------------------------------------------

fn obj(name: &str, deps: &[&str]) -> SqlObject {
    SqlObject::new(public(name), SqlObjectKind::Other, "SELECT 1")
        .depends_on(deps.iter().map(|d| public(d)))
}

#[test]
fn dependencies_resolve_to_every_kind_of_item() {
    let m = Model::new()
        .with_table(table("t"))
        .with_enum(Enum::new(public("e"), ["a"]))
        .with_sequence(Sequence::new(public("s")))
        .with_object(obj("after", &["before"]))
        .with_object(obj("before", &["t", "e", "s"]));
    expect_ok(&m);
    let m = Model::new().with_object(obj("o", &["ghost", "t"]));
    expect(
        &m,
        &[
            (K::UnknownDependency, "object public.o"),
            (K::UnknownDependency, "object public.o"),
        ],
    );
}

#[test]
fn dependency_cycles() {
    expect(
        &Model::new().with_object(obj("a", &["a"])),
        &[(K::DependencyCycle, "object public.a")],
    );
    let two = errors(
        &Model::new()
            .with_object(obj("a", &["b"]))
            .with_object(obj("b", &["a"])),
    );
    assert!(
        !two.is_empty() && two.iter().all(|e| e.kind == K::DependencyCycle),
        "{two:?}"
    );
    let three = Model::new()
        .with_object(obj("a", &["b"]))
        .with_object(obj("b", &["c"]))
        .with_object(obj("c", &["a"]))
        .with_object(obj("d", &["a"]));
    let errs = errors(&three);
    assert!(
        !errs.is_empty() && errs.iter().all(|e| e.kind == K::DependencyCycle),
        "{errs:?}"
    );
    // a diamond is not a cycle
    let diamond = Model::new()
        .with_object(obj("top", &["l", "r"]))
        .with_object(obj("l", &["bottom"]))
        .with_object(obj("r", &["bottom"]))
        .with_object(obj("bottom", &[]));
    expect_ok(&diamond);
}

// ---- all problems at once ----------------------------------------------------------------------------------------

#[test]
fn every_problem_is_returned_in_one_call() {
    let m = Model::new()
        .with_enum(Enum::new(ObjectName::new("nope", "e"), ["a", "a"]))
        .with_table(
            Table::new(public("invoices"))
                .column(Column::new(
                    "total",
                    SqlType::Numeric {
                        precision: Some(0),
                        scale: None,
                    },
                ))
                .column(Column::new("status", SqlType::Enum(public("missing"))))
                .column(Column::new("n", SqlType::Text).identity(IdentityKind::Always))
                .primary_key(PrimaryKey::new(["total"]))
                .foreign_key(ForeignKey::new(["n"], public("gone"), ["id"]).named("f")),
        )
        .with_object(obj("o", &["o", "ghost"]));
    let errs = expect(
        &m,
        &[
            (K::UndeclaredSchema, "enum nope.e"),
            (K::DuplicateName, "enum nope.e"),
            (K::InvalidType, "table public.invoices, column total"),
            (K::UnknownEnum, "table public.invoices, column status"),
            (
                K::ConflictingColumnOptions,
                "table public.invoices, column n",
            ),
            (
                K::NullablePrimaryKey,
                "table public.invoices, primary key invoices_pkey",
            ),
            (K::UnknownTable, "table public.invoices, foreign key f"),
            (K::DependencyCycle, "object public.o"),
            (K::UnknownDependency, "object public.o"),
        ],
    );
    // deterministic: same model, same list, same order
    assert_eq!(errors(&m), errs);
}
