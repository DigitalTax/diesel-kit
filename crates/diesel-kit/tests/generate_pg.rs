//! `generate` against PostgreSQL (issue #5, `docs/generate.md`): for every old -> new pair, database A is built with
//! the migration empty -> new and database B with empty -> old then old -> new (each migration in one transaction, as
//! `migrate` runs it). The catalogs are compared by name: schemas, enums (labels in order), sequences, tables (RLS,
//! grants), columns (type, nullability, default, identity and its sequence options, generated expression),
//! constraints, indexes, functions, triggers, policies, views and extensions. Column order and identity sequence names
//! are documented drift: printed as `DRIFT`, not compared.
//!
//! Runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres:15+ container>`, for example
//! `docker run --rm -d --name dk5-pg16 -e POSTGRES_PASSWORD=x postgres:16-alpine`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::type_complexity,
    clippy::semicolon_if_nothing_returned,
    reason = "tests"
)]

mod common;
mod generate_support;

use common::known_failure;
use diesel_kit::Model;
use diesel_kit::generate::{self, GenerateError};
use diesel_kit::model::{
    Check, Column, Deferral, Enum, ForeignKey, IdentityKind, Index, IndexColumn, IndexMethod,
    NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence, SqlObject, SqlObjectKind,
    SqlType, Table, Unique,
};
use generate_support::{
    Failure, Gen, Scripted, clear_hints, container, describe, differential, function_sql, public,
    scripted, signature, view_sql,
};

// ---- harness -----------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Expect {
    /// The migration applies and the catalogs match; it is not empty.
    Same,
    /// Nothing changes: `plan` returns `None`.
    Nothing,
    /// Either `generate` refuses with `EnumValueUsed`, or applying fails loudly, or the catalogs match. Never a silent
    /// difference.
    LoudOrSame,
}

struct Case {
    id: &'static str,
    old: Model,
    new: Model,
    resolver: Option<Scripted>,
    expect: Expect,
}

fn case(id: &'static str, old: Model, new: Model) -> Case {
    Case {
        id,
        old,
        new,
        resolver: None,
        expect: Expect::Same,
    }
}

impl Case {
    fn resolver(mut self, script: &[(&str, &str, &str)]) -> Self {
        self.resolver = Some(Scripted::new(script));
        self
    }
    fn expect(mut self, e: Expect) -> Self {
        self.expect = e;
        self
    }
}

fn check(c: &str, case: &Case) -> Result<(), String> {
    // every pair must also be plannable from a snapshot and give a statement
    let snap = generate::plan(None, &case.old, None)
        .map_err(|e| format!("old model rejected: {e}"))?
        .map(|m| m.snapshot);
    let mut r = case.resolver.clone();
    let step = generate::plan(
        snap.as_ref(),
        &case.new,
        r.as_mut().map(|r| r as &mut dyn generate::RenameResolver),
    );
    match (case.expect, &step) {
        (Expect::Nothing, Ok(None)) => return Ok(()),
        (Expect::Nothing, Ok(Some(m))) => {
            return Err(format!("expected no change, got:\n{}", m.sql));
        }
        (Expect::Same, Ok(None)) => return Err("expected a migration, got None".to_owned()),
        (Expect::LoudOrSame, Err(GenerateError::EnumValueUsed { .. })) => return Ok(()),
        _ => {}
    }
    let models = [case.old.clone(), case.new.clone()];
    let mut rs = [None, case.resolver.clone()];
    match differential(c, &models, &mut rs) {
        Ok(d) => {
            if !d.drift.is_empty() {
                eprintln!("DRIFT {}: {:?}", case.id, d.drift);
            }
            Ok(())
        }
        Err(Failure::Migrated(..)) if matches!(case.expect, Expect::LoudOrSame) => Ok(()),
        Err(f) => Err(describe(&f)),
    }
}

/// Runs the cases in parallel, then reports each one through `known_failure` under its id.
fn run(cases: Vec<Case>) {
    let Some(c) = container() else { return };
    let results: Vec<(&'static str, Result<(), String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = cases
            .chunks(cases.len().div_ceil(6).max(1))
            .map(|chunk| {
                let c = &c;
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|k| (k.id, check(c, k)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    for (id, r) in &results {
        if let Err(e) = r {
            eprintln!("FAILED {id}: {}", e.chars().take(3000).collect::<String>());
        }
    }
    for (id, r) in results {
        known_failure(id, || {
            if let Err(e) = r {
                panic!("{id}: {e}");
            }
        });
    }
    let cascades = generate_support::take_cascades();
    assert!(
        cascades.is_empty(),
        "diesel-kit emitted CASCADE: {cascades:?}"
    );
}

// ---- builders ----------------------------------------------------------------------------------------------------

fn tb(name: &str) -> Table {
    Table::new(public(name))
}

fn int(name: &str) -> Column {
    Column::new(name, SqlType::Integer)
}

fn id_table(name: &str) -> Table {
    tb(name)
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]))
}

fn model(tables: impl IntoIterator<Item = Table>) -> Model {
    tables.into_iter().fold(Model::new(), Model::with_table)
}

fn mood() -> ObjectName {
    public("mood")
}

fn mood_enum(labels: &[&str]) -> Enum {
    Enum::new(mood(), labels.iter().copied())
}

fn ty_mood() -> SqlType {
    SqlType::Enum(mood())
}

/// A table that uses enum `mood` every way the recreate path must handle.
fn mood_users(labels_in_use: &str) -> Table {
    id_table("people")
        .column(
            Column::new("m", ty_mood())
                .not_null()
                .default_literal(labels_in_use),
        )
        .column(Column::new("ms", ty_mood().array()).default_sql("'{}'"))
        .check(Check::new(
            "people_m_ck",
            format!("m <> '{labels_in_use}' OR id > 0"),
        ))
        .index(Index::new("people_m_idx", [IndexColumn::column("m")]))
        .index(
            Index::new("people_m_part", [IndexColumn::column("id")])
                .where_clause(format!("m = '{labels_in_use}'")),
        )
        .index(Index::new(
            "people_m_expr",
            [IndexColumn::expression("(m = 'a')")],
        ))
        .unique(Unique::new(["m", "id"]))
}

fn view(name: &str, table: &str) -> SqlObject {
    let (c, d) = view_sql(&public(name), &public(table));
    SqlObject::new(public(name), SqlObjectKind::View, c)
        .drop_sql(d)
        .depends_on([public(table)])
}

fn func(name: &str, body: usize) -> SqlObject {
    let (c, d) = function_sql(&public(name), body);
    SqlObject::new(public(name), SqlObjectKind::Function, c).drop_sql(d)
}

// ---- schemas -----------------------------------------------------------------------------------------------------

#[test]
fn pg_schemas() {
    let base = model([id_table("t")]);
    let with_app = base
        .clone()
        .with_schema("app")
        .with_table(Table::new(ObjectName::new("app", "x")).column(int("id")));
    let moved = Model::new().with_schema("app").with_table(
        Table::new(ObjectName::new("app", "t"))
            .column(int("id").identity(IdentityKind::Always))
            .primary_key(PrimaryKey::new(["id"]))
            .column(Column::new("n", SqlType::Text))
            .index(Index::new("t_n_idx", [IndexColumn::column("n")]))
            .check(Check::new("t_n_ck", "length(n) > 0")),
    );
    let unmoved = Model::new().with_schema("app").with_table(
        tb("t")
            .column(int("id").identity(IdentityKind::Always))
            .primary_key(PrimaryKey::new(["id"]))
            .column(Column::new("n", SqlType::Text))
            .index(Index::new("t_n_idx", [IndexColumn::column("n")]))
            .check(Check::new("t_n_ck", "length(n) > 0")),
    );
    let mut moved_renamed = moved.clone();
    moved_renamed.tables[0].name = ObjectName::new("app", "t2");
    let enum_public = Model::new()
        .with_schema("app")
        .with_enum(mood_enum(&["a", "b"]))
        .with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal("a")));
    let enum_app = Model::new()
        .with_schema("app")
        .with_enum(Enum::new(ObjectName::new("app", "mood"), ["a", "b"]))
        .with_table(id_table("t").column(
            Column::new("m", SqlType::Enum(ObjectName::new("app", "mood"))).default_literal("a"),
        ));
    run(vec![
        case(
            "pg.schema_create_with_table",
            base.clone(),
            with_app.clone(),
        ),
        case("pg.schema_drop_with_table", with_app, base),
        case("pg.table_move_schema", unmoved.clone(), moved.clone())
            .resolver(&[("table", "app.t", "public.t")]),
        case(
            "pg.table_move_schema_and_rename",
            unmoved.clone(),
            moved_renamed,
        )
        .resolver(&[("table", "app.t2", "public.t")]),
        case("pg.table_move_back_to_public", moved, unmoved)
            .resolver(&[("table", "public.t", "app.t")]),
        case("pg.enum_move_schema", enum_public, enum_app).resolver(&[(
            "enum",
            "app.mood",
            "public.mood",
        )]),
    ]);
}

// ---- enums -------------------------------------------------------------------------------------------------------

#[test]
fn pg_enums() {
    let with = |labels: &[&str]| {
        Model::new()
            .with_enum(mood_enum(labels))
            .with_table(mood_users("a"))
    };
    let only_enum = |labels: &[&str]| Model::new().with_enum(mood_enum(labels));
    let renamed = Model::new()
        .with_enum(Enum::new(public("feeling"), ["a", "b", "c"]).renamed_from("mood"))
        .with_table({
            let mut t = mood_users("a");
            for c in &mut t.columns {
                if c.name == "m" {
                    c.ty = SqlType::Enum(public("feeling"));
                }
                if c.name == "ms" {
                    c.ty = SqlType::Enum(public("feeling")).array();
                }
            }
            t
        });
    let renamed_and_reordered = {
        let mut m = renamed.clone();
        m.enums[0].values = vec!["c".into(), "b".into(), "a".into()];
        m
    };
    let fn_on_enum = |labels: &[&str], body: &str| {
        with(labels).with_object(
            SqlObject::new(
                public("mood_fn"),
                SqlObjectKind::Function,
                format!(
                    "CREATE FUNCTION public.mood_fn(x public.mood) RETURNS text LANGUAGE sql AS $$ SELECT {body} $$"
                ),
            )
            .drop_sql("DROP FUNCTION public.mood_fn(public.mood)")
            .depends_on([mood()]),
        )
    };
    let view_on_enum_table = |labels: &[&str]| with(labels).with_object(view("people_v", "people"));
    let long = "e".repeat(63);
    let long_enum = |labels: &[&str]| {
        Model::new()
            .with_enum(Enum::new(public(&long), labels.iter().copied()))
            .with_table(id_table("t").column(Column::new("m", SqlType::Enum(public(&long)))))
    };
    let other_schema_user = |labels: &[&str]| {
        Model::new()
            .with_schema("app")
            .with_enum(mood_enum(labels))
            .with_table(
                Table::new(ObjectName::new("app", "u"))
                    .column(Column::new("m", ty_mood()).default_literal("a")),
            )
    };
    let fk_enum = |labels: &[&str]| {
        Model::new()
            .with_enum(mood_enum(labels))
            .with_table(
                tb("kinds")
                    .column(Column::new("m", ty_mood()).not_null())
                    .primary_key(PrimaryKey::new(["m"])),
            )
            .with_table(
                tb("uses")
                    .column(Column::new("m", ty_mood()))
                    .foreign_key(ForeignKey::new(["m"], public("kinds"), ["m"])),
            )
    };
    run(vec![
        case("pg.enum_create", model([]), only_enum(&["a", "b"])),
        case("pg.enum_drop_unused", only_enum(&["a"]), model([])),
        case(
            "pg.enum_add_label_head",
            with(&["a", "b", "c"]),
            with(&["z", "a", "b", "c"]),
        ),
        case(
            "pg.enum_add_label_middle",
            with(&["a", "b", "c"]),
            with(&["a", "b", "m", "c"]),
        ),
        case(
            "pg.enum_add_label_tail",
            with(&["a", "b", "c"]),
            with(&["a", "b", "c", "z"]),
        ),
        case(
            "pg.enum_add_labels_everywhere",
            with(&["a", "b", "c"]),
            with(&["h1", "h2", "a", "m1", "b", "m2", "m3", "c", "t1"]),
        ),
        case(
            "pg.enum_add_label_quotes_unicode",
            with(&["a", "b", "c"]),
            with(&["a", "it's", "b", "✓ ñ", "c"]),
        ),
        case(
            "pg.enum_remove_label",
            with(&["a", "b", "c"]),
            with(&["a", "c"]),
        ),
        case(
            "pg.enum_reorder",
            with(&["a", "b", "c"]),
            with(&["c", "a", "b"]),
        ),
        case(
            "pg.enum_remove_and_add",
            with(&["a", "b", "c"]),
            with(&["a", "d"]),
        ),
        case(
            "pg.enum_rename_hint",
            with(&["a", "b", "c"]),
            renamed.clone(),
        ),
        case(
            "pg.enum_rename_and_reorder",
            with(&["a", "b", "c"]),
            renamed_and_reordered,
        ),
        case(
            "pg.enum_recreate_function_dependent",
            fn_on_enum(&["a", "b"], "x::text"),
            fn_on_enum(&["b", "a"], "x::text"),
        ),
        case(
            "pg.enum_recreate_view_dependent",
            view_on_enum_table(&["a", "b"]),
            view_on_enum_table(&["b", "a"]),
        ),
        case(
            "pg.enum_recreate_63_byte_name",
            long_enum(&["a", "b"]),
            long_enum(&["b", "a"]),
        ),
        case(
            "pg.enum_recreate_used_in_other_schema",
            other_schema_user(&["a", "b"]),
            other_schema_user(&["b", "a"]),
        ),
        case(
            "pg.enum_recreate_fk_between_enum_columns",
            fk_enum(&["a", "b"]),
            fk_enum(&["b", "a"]),
        ),
        case(
            "pg.enum_add_label_fk_between_enum_columns",
            fk_enum(&["a", "b"]),
            fk_enum(&["a", "b", "c"]),
        ),
    ]);
}

/// A generated column that reads an enum column: the recreate path retypes the column, which PostgreSQL refuses
/// while a generated column uses it ("cannot alter type of a column used by a generated column").
#[test]
fn pg_enum_recreate_with_generated_dependent() {
    let with = |labels: &[&str]| {
        Model::new().with_enum(mood_enum(labels)).with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()))
                .column(Column::new("mt", SqlType::Boolean).generated_always_as("m IS NULL")),
        )
    };
    run(vec![case(
        "pg.enum_recreate_generated_dependent",
        with(&["a", "b"]),
        with(&["b", "a"]),
    )]);
}

// ---- sequences ---------------------------------------------------------------------------------------------------

#[test]
fn pg_sequences() {
    let s = |seq: Sequence| Model::new().with_sequence(seq);
    let base = || Sequence::new(public("s"));
    let used = |seq: Sequence| {
        s(seq).with_table(tb("t").column(int("n").default_sql("nextval('public.s'::regclass)")))
    };
    run(vec![
        case("pg.sequence_create_defaults", model([]), s(base())),
        case(
            "pg.sequence_create_all_options",
            model([]),
            s(base()
                .start(10)
                .increment(5)
                .min_value(10)
                .max_value(1000)
                .cache(20)
                .cycle()),
        ),
        case(
            "pg.sequence_create_descending",
            model([]),
            s(base().increment(-1)),
        ),
        case("pg.sequence_drop", s(base()), model([])),
        case("pg.sequence_alter_start", s(base()), s(base().start(42))),
        case(
            "pg.sequence_alter_increment",
            s(base()),
            s(base().increment(3)),
        ),
        case(
            "pg.sequence_alter_bounds",
            s(base()),
            s(base().min_value(5).max_value(500)),
        ),
        case(
            "pg.sequence_alter_cache_cycle",
            s(base()),
            s(base().cache(9).cycle()),
        ),
        case(
            "pg.sequence_alter_to_descending",
            s(base()),
            s(base().increment(-1)),
        ),
        case(
            "pg.sequence_alter_from_descending",
            s(base().increment(-1)),
            s(base()),
        ),
        case(
            "pg.sequence_alter_reset_to_defaults",
            s(base()
                .start(10)
                .increment(5)
                .min_value(10)
                .max_value(1000)
                .cache(20)
                .cycle()),
            s(base()),
        ),
        case(
            "pg.sequence_alter_used_by_default",
            used(base()),
            used(base().increment(2)),
        ),
        case(
            "pg.sequence_rename_resolver",
            s(base().start(7)),
            Model::new().with_sequence(Sequence::new(public("s2")).start(7)),
        )
        .resolver(&[("sequence", "public.s2", "public.s")]),
        case(
            "pg.sequence_move_schema_resolver",
            s(base().start(7)).with_schema("app"),
            Model::new()
                .with_schema("app")
                .with_sequence(Sequence::new(ObjectName::new("app", "s")).start(7)),
        )
        .resolver(&[("sequence", "app.s", "public.s")]),
        case(
            "pg.sequence_create_and_drop_no_resolver",
            s(base().start(7)),
            Model::new().with_sequence(Sequence::new(public("s2")).start(7)),
        ),
    ]);
}

// ---- tables and columns ------------------------------------------------------------------------------------------

fn rich(name: &str) -> Table {
    tb(name)
        .column(Column::new("id", SqlType::BigInt).identity(IdentityKind::Always))
        .column(Column::new("email", SqlType::Varchar(Some(120))).not_null())
        .column(Column::new("parent_id", SqlType::BigInt))
        .column(
            Column::new(
                "total",
                SqlType::Numeric {
                    precision: Some(10),
                    scale: Some(2),
                },
            )
            .default_literal(0_i64),
        )
        .primary_key(PrimaryKey::new(["id"]))
        .unique(Unique::new(["email"]))
        .check(Check::new(format!("{name}_total_ck"), "total >= 0"))
        .index(Index::new(
            format!("{name}_parent_idx"),
            [IndexColumn::column("parent_id")],
        ))
}

#[test]
fn pg_tables() {
    let with_fk = |name: &str| {
        let t = rich(name);
        let t = t.foreign_key(
            ForeignKey::new(["parent_id"], public(name), ["id"])
                .on_delete(ReferentialAction::Cascade),
        );
        let child = id_table("child")
            .column(Column::new("owner_id", SqlType::BigInt))
            .foreign_key(ForeignKey::new(["owner_id"], public(name), ["id"]));
        model([t, child])
    };
    let renamed = {
        let mut m = with_fk("accounts");
        m.tables[0].renamed_from = Some("users".into());
        m
    };
    let cycle = |n: usize| {
        let names = ["ca", "cb", "cc"];
        model((0..n).map(|i| {
            id_table(names[i])
                .column(int("next"))
                .foreign_key(ForeignKey::new(
                    ["next"],
                    public(names[(i + 1) % n]),
                    ["id"],
                ))
        }))
    };
    let keep = id_table("keep");
    let all_types = tb("types")
        .column(Column::new("a", SqlType::SmallInt))
        .column(Column::new("b", SqlType::Real))
        .column(Column::new("c", SqlType::DoublePrecision))
        .column(Column::new("d", SqlType::Char(None)))
        .column(Column::new("e", SqlType::Varchar(None)))
        .column(Column::new(
            "f",
            SqlType::Time {
                precision: Some(2),
                with_time_zone: true,
            },
        ))
        .column(Column::new(
            "g",
            SqlType::Timestamp {
                precision: None,
                with_time_zone: false,
            },
        ))
        .column(Column::new("h", SqlType::Interval { precision: Some(3) }))
        .column(Column::new("i", SqlType::Bytea))
        .column(Column::new("j", SqlType::Json))
        .column(Column::new("k", SqlType::Inet))
        .column(Column::new("l", SqlType::Cidr))
        .column(Column::new(
            "m",
            SqlType::Numeric {
                precision: None,
                scale: None,
            },
        ))
        .column(Column::new("n", SqlType::Integer.array().array()))
        .column(Column::new("o", SqlType::Custom("money".into())))
        .column(Column::new("p", SqlType::Uuid).default_sql("gen_random_uuid()"));
    run(vec![
        case("pg.table_create_rich", model([]), with_fk("users")),
        case(
            "pg.table_create_all_types",
            model([]),
            model([all_types.clone()]),
        ),
        case(
            "pg.table_drop_all_types",
            model([all_types, keep.clone()]),
            model([keep.clone()]),
        ),
        case("pg.table_drop_rich", with_fk("users"), model([])),
        case("pg.table_rename_hint", with_fk("users"), renamed.clone()),
        case("pg.table_rename_resolver", with_fk("users"), {
            let mut m = renamed;
            m.tables[0].renamed_from = None;
            m
        })
        .resolver(&[("table", "public.accounts", "public.users")]),
        case(
            "pg.table_create_and_drop_always_create",
            with_fk("users"),
            with_fk("accounts"),
        )
        .resolver(&[]),
        case(
            "pg.fk_cycle_of_three_created",
            model([keep.clone()]),
            model([keep.clone()])
                .with_table(cycle(3).tables[0].clone())
                .with_table(cycle(3).tables[1].clone())
                .with_table(cycle(3).tables[2].clone()),
        ),
        case(
            "pg.fk_cycle_of_three_dropped",
            model([keep.clone()])
                .with_table(cycle(3).tables[0].clone())
                .with_table(cycle(3).tables[1].clone())
                .with_table(cycle(3).tables[2].clone()),
            model([keep.clone()]),
        ),
        case("pg.fk_cycle_of_two_created", model([]), cycle(2)),
        case(
            "pg.rls_enable",
            model([id_table("t")]),
            model([id_table("t").row_level_security()]),
        ),
        case(
            "pg.rls_disable",
            model([id_table("t").row_level_security()]),
            model([id_table("t")]),
        ),
        case(
            "pg.rls_enable_with_policy",
            model([id_table("t")]),
            model([id_table("t").row_level_security()]).with_object(
                SqlObject::new(
                    public("t_p"),
                    SqlObjectKind::Policy,
                    "CREATE POLICY t_p ON public.t USING (id > 0)",
                )
                .drop_sql("DROP POLICY t_p ON public.t")
                .depends_on([public("t")]),
            ),
        ),
    ]);
}

#[test]
fn pg_columns() {
    let t = |cols: Vec<Column>| model([cols.into_iter().fold(id_table("t"), Table::column)]);
    let text = |n: &str| Column::new(n, SqlType::Text);
    let ident = |k| int("n").identity(k);
    let bigident = |k| Column::new("n", SqlType::BigInt).identity(k);
    let g2 = |e: &str| int("g").generated_always_as(e);
    run(vec![
        case("pg.column_add_nullable", t(vec![]), t(vec![text("a")])),
        case(
            "pg.column_add_not_null_default",
            t(vec![]),
            t(vec![text("a").not_null().default_literal("x")]),
        ),
        case(
            "pg.column_add_identity",
            t(vec![]),
            t(vec![ident(IdentityKind::Always)]),
        ),
        case(
            "pg.column_add_generated",
            t(vec![int("a")]),
            t(vec![int("a"), g2("a * 2")]),
        ),
        // documented drift: a column added in the middle lands at the end (printed as DRIFT, not compared)
        case(
            "pg.column_add_in_the_middle",
            t(vec![text("a"), text("c")]),
            t(vec![text("a"), text("b"), text("c")]),
        ),
        case(
            "pg.column_drop",
            t(vec![text("a"), text("b")]),
            t(vec![text("b")]),
        ),
        case(
            "pg.column_rename_hint",
            t(vec![text("a")]),
            t(vec![text("b").renamed_from("a")]),
        ),
        case(
            "pg.column_rename_resolver",
            t(vec![text("a")]),
            t(vec![text("b")]),
        )
        .resolver(&[("column", "b", "a")]),
        case(
            "pg.column_create_and_drop_always_create",
            t(vec![text("a")]),
            t(vec![text("b")]),
        )
        .resolver(&[]),
        case(
            "pg.column_set_not_null",
            t(vec![text("a")]),
            t(vec![text("a").not_null()]),
        ),
        case(
            "pg.column_drop_not_null",
            t(vec![text("a").not_null()]),
            t(vec![text("a")]),
        ),
        case(
            "pg.column_set_default",
            t(vec![text("a")]),
            t(vec![text("a").default_literal("x")]),
        ),
        case(
            "pg.column_change_default",
            t(vec![text("a").default_literal("x")]),
            t(vec![text("a").default_sql("'y' || 'z'")]),
        ),
        case(
            "pg.column_drop_default",
            t(vec![text("a").default_literal("x")]),
            t(vec![text("a")]),
        ),
        case(
            "pg.column_default_expression",
            t(vec![int("a")]),
            t(vec![int("a").default_sql("1 + 2")]),
        ),
        case(
            "pg.identity_add_to_plain",
            t(vec![int("n").not_null()]),
            t(vec![ident(IdentityKind::ByDefault)]),
        ),
        case(
            "pg.identity_add_to_nullable_with_default",
            t(vec![int("n").default_literal(5_i64)]),
            t(vec![ident(IdentityKind::Always)]),
        ),
        case(
            "pg.identity_drop",
            t(vec![ident(IdentityKind::Always)]),
            t(vec![int("n").not_null()]),
        ),
        case(
            "pg.identity_drop_to_nullable",
            t(vec![ident(IdentityKind::Always)]),
            t(vec![int("n")]),
        ),
        case(
            "pg.identity_drop_to_default",
            t(vec![ident(IdentityKind::Always)]),
            t(vec![int("n").not_null().default_literal(1_i64)]),
        ),
        case(
            "pg.identity_switch_kind",
            t(vec![ident(IdentityKind::Always)]),
            t(vec![ident(IdentityKind::ByDefault)]),
        ),
        case(
            "pg.identity_retype_int_to_bigint",
            t(vec![ident(IdentityKind::Always)]),
            t(vec![bigident(IdentityKind::Always)]),
        ),
        case(
            "pg.generated_change_expression",
            t(vec![int("a"), g2("a * 2")]),
            t(vec![int("a"), g2("a * 3")]),
        ),
        case(
            "pg.generated_to_plain",
            t(vec![int("a"), g2("a * 2")]),
            t(vec![int("a"), int("g")]),
        ),
        case(
            "pg.plain_to_generated",
            t(vec![int("a"), int("g")]),
            t(vec![int("a"), g2("a * 2")]),
        ),
        case(
            "pg.generated_change_rebuilds_constraints",
            model([id_table("t")
                .column(int("a"))
                .column(g2("a * 2"))
                .unique(Unique::new(["g"]))
                .check(Check::new("t_g_ck", "g >= 0"))
                .index(Index::new("t_g_idx", [IndexColumn::column("g")]))]),
            model([id_table("t")
                .column(int("a"))
                .column(g2("a * 3"))
                .unique(Unique::new(["g"]))
                .check(Check::new("t_g_ck", "g >= 0"))
                .index(Index::new("t_g_idx", [IndexColumn::column("g")]))]),
        ),
        case(
            "pg.generated_change_on_referenced_table",
            model([
                id_table("t").column(int("a")).column(g2("a * 2")),
                id_table("c")
                    .column(int("t_id"))
                    .foreign_key(ForeignKey::new(["t_id"], public("t"), ["id"])),
            ]),
            model([
                id_table("t").column(int("a")).column(g2("a * 3")),
                id_table("c")
                    .column(int("t_id"))
                    .foreign_key(ForeignKey::new(["t_id"], public("t"), ["id"])),
            ]),
        ),
        // the base of a generated column goes away with the generated column
        case(
            "pg.drop_column_and_its_generated_column",
            t(vec![int("a"), g2("a * 2")]),
            t(vec![]),
        ),
        // the base goes away, the generated column stays as a plain column
        case(
            "pg.drop_base_of_generated_keep_plain",
            t(vec![int("a"), g2("a * 2"), int("b")]),
            t(vec![int("g"), int("b")]),
        ),
        // the generated column now reads another column
        case(
            "pg.drop_base_of_generated_new_expression",
            t(vec![int("a"), int("b"), g2("a * 2")]),
            t(vec![int("b"), g2("b * 2")]),
        ),
        // a type change of a column read by an unchanged generated column
        case(
            "pg.retype_base_of_generated",
            t(vec![
                int("a"),
                Column::new("g", SqlType::BigInt).generated_always_as("a * 2"),
            ]),
            t(vec![
                Column::new("a", SqlType::BigInt),
                Column::new("g", SqlType::BigInt).generated_always_as("a * 2"),
            ]),
        ),
    ]);
}

/// Every type change the generator knows, each from a column with a default when the type has one.
#[test]
fn pg_type_changes() {
    use SqlType as T;
    let enums = [mood(), public("other")];
    let base = |ty: &T, default: bool| {
        let mut g = Gen::new(1);
        let mut c = Column::new("c", ty.clone());
        let m0 = Model::new()
            .with_enum(mood_enum(&["a", "b"]))
            .with_enum(Enum::new(public("other"), ["a", "z"]));
        if default {
            c.default = g.default_for(ty, &m0);
        }
        m0.with_table(
            id_table("t")
                .column(c)
                .index(Index::new("t_c_idx", [IndexColumn::column("c")])),
        )
    };
    let froms = [
        T::SmallInt,
        T::Integer,
        T::BigInt,
        T::Numeric {
            precision: Some(10),
            scale: Some(2),
        },
        T::Text,
        T::Varchar(Some(20)),
        T::Char(Some(3)),
        T::Boolean,
        T::Date,
        T::Timestamp {
            precision: Some(3),
            with_time_zone: true,
        },
        T::Timestamp {
            precision: Some(3),
            with_time_zone: false,
        },
        T::Jsonb,
        T::Json,
        T::Uuid,
        T::Text.array(),
        T::Integer.array(),
        T::Enum(mood()),
        T::Enum(mood()).array(),
    ];
    let mut cases = Vec::new();
    let mut ids = Vec::new();
    for from in &froms {
        let mut targets = generate_support::retype_targets(from, &enums);
        // the enum bridges and a few extra pairs
        match from {
            T::Integer => targets.push(T::Enum(mood())),
            T::Enum(_) => targets.push(T::Integer),
            T::Array(i) if matches!(**i, T::Enum(_)) => {
                targets.extend([T::Text.array(), T::Enum(public("other")).array()])
            }
            T::Array(i) if **i == T::Text => targets.push(T::Enum(mood()).array()),
            T::Timestamp { .. } => targets.push(T::Time {
                precision: None,
                with_time_zone: false,
            }),
            _ => {}
        }
        for to in targets.into_iter().filter(|t| t != from) {
            for default in [false, true] {
                // gin-less btree index on json is impossible: drop it there
                let strip = |mut m: Model| {
                    if matches!(m.tables[0].columns[1].ty, T::Json) {
                        m.tables[0].indexes.clear();
                    }
                    m
                };
                let old = strip(base(from, default));
                let mut new = strip(base(&to, default));
                if matches!(old.tables[0].columns[1].ty, T::Json) || matches!(to, T::Json) {
                    new.tables[0].indexes.clear();
                }
                let id: &'static str = format!(
                    "pg.retype.{from}->{to}{}",
                    if default { "+default" } else { "" }
                )
                .leak();
                ids.push(id);
                cases.push(case(id, old, new));
            }
        }
    }
    assert!(cases.len() > 80, "{} pairs", cases.len());
    eprintln!("{} type-change cases", cases.len());
    run(cases);
}

// ---- keys, checks and indexes ------------------------------------------------------------------------------------

#[test]
fn pg_constraints_and_indexes() {
    let t = |f: fn(Table) -> Table| {
        model([f(id_table("t")
            .column(int("a"))
            .column(int("b"))
            .column(Column::new("s", SqlType::Text))
            .column(Column::new("j", SqlType::Jsonb)))])
    };
    let parent = || {
        id_table("p")
            .column(int("x").not_null())
            .unique(Unique::new(["x"]))
    };
    let fk = |f: ForeignKey| {
        model([
            parent(),
            id_table("c")
                .column(int("px"))
                .column(int("py"))
                .foreign_key(f),
        ])
    };
    let base_fk = || ForeignKey::new(["px"], public("p"), ["id"]);
    let composite = |m: Model| {
        let mut m = m;
        m.tables[0] = m.tables[0].clone().unique(Unique::new(["id", "x"]));
        m
    };
    run(vec![
        case(
            "pg.pk_add",
            t(|t| {
                let mut t = t;
                t.primary_key = None;
                t
            }),
            t(|t| t),
        ),
        case(
            "pg.pk_drop",
            t(|t| t),
            t(|t| {
                let mut t = t;
                t.primary_key = None;
                t
            }),
        ),
        case(
            "pg.pk_change_columns",
            t(|t| t),
            t(|t| {
                let mut t = t.column(int("k").not_null());
                t.primary_key = None;
                t.primary_key(PrimaryKey::new(["id", "k"]))
            }),
        ),
        case(
            "pg.pk_rename_resolver",
            t(|t| t),
            t(|t| {
                let mut t = t;
                t.primary_key = None;
                t.primary_key(PrimaryKey::new(["id"]).named("t_pk"))
            }),
        )
        .resolver(&[("constraint", "t_pk", "t_pkey")]),
        case(
            "pg.pk_rename_no_resolver",
            t(|t| t),
            t(|t| {
                let mut t = t;
                t.primary_key = None;
                t.primary_key(PrimaryKey::new(["id"]).named("t_pk"))
            }),
        ),
        case(
            "pg.unique_add",
            t(|t| t),
            t(|t| t.unique(Unique::new(["a", "b"]))),
        ),
        case(
            "pg.unique_drop",
            t(|t| t.unique(Unique::new(["a"]))),
            t(|t| t),
        ),
        case(
            "pg.unique_nulls_not_distinct",
            t(|t| t.unique(Unique::new(["a"]))),
            t(|t| t.unique(Unique::new(["a"]).nulls_not_distinct())),
        ),
        case(
            "pg.unique_change_columns_same_name",
            t(|t| t.unique(Unique::new(["a"]).named("t_uq"))),
            t(|t| t.unique(Unique::new(["b"]).named("t_uq"))),
        ),
        case(
            "pg.check_add",
            t(|t| t),
            t(|t| t.check(Check::new("t_ck", "a > b"))),
        ),
        case(
            "pg.check_drop",
            t(|t| t.check(Check::new("t_ck", "a > b"))),
            t(|t| t),
        ),
        case(
            "pg.check_change",
            t(|t| t.check(Check::new("t_ck", "a > b"))),
            t(|t| t.check(Check::new("t_ck", "a >= b AND s <> ''"))),
        ),
        case(
            "pg.index_add_plain",
            t(|t| t),
            t(|t| t.index(Index::new("t_a_idx", [IndexColumn::column("a")]))),
        ),
        case(
            "pg.index_add_unique_desc_nulls",
            t(|t| t),
            t(|t| {
                t.index(
                    Index::new(
                        "t_ab_idx",
                        [
                            IndexColumn::column("a").desc().nulls(NullsOrder::Last),
                            IndexColumn::column("b").nulls(NullsOrder::First),
                        ],
                    )
                    .unique(),
                )
            }),
        ),
        case(
            "pg.index_add_gin",
            t(|t| t),
            t(|t| {
                t.index(Index::new("t_j_idx", [IndexColumn::column("j")]).method(IndexMethod::Gin))
            }),
        ),
        case(
            "pg.index_add_hash",
            t(|t| t),
            t(|t| {
                t.index(Index::new("t_s_idx", [IndexColumn::column("s")]).method(IndexMethod::Hash))
            }),
        ),
        case(
            "pg.index_add_brin",
            t(|t| t),
            t(|t| {
                t.index(
                    Index::new("t_a_brin", [IndexColumn::column("a")]).method(IndexMethod::Brin),
                )
            }),
        ),
        case(
            "pg.index_add_opclass",
            t(|t| t),
            t(|t| {
                t.index(Index::new(
                    "t_s_like",
                    [IndexColumn::column("s").opclass("text_pattern_ops")],
                ))
            }),
        ),
        case(
            "pg.index_add_include",
            t(|t| t),
            t(|t| t.index(Index::new("t_a_inc", [IndexColumn::column("a")]).include(["b", "s"]))),
        ),
        case(
            "pg.index_add_partial",
            t(|t| t),
            t(|t| {
                t.index(
                    Index::new("t_a_part", [IndexColumn::column("a")])
                        .where_clause("b > 0 AND s IS NOT NULL"),
                )
            }),
        ),
        case(
            "pg.index_add_expression",
            t(|t| t),
            t(|t| {
                t.index(Index::new(
                    "t_lower",
                    [
                        IndexColumn::expression("lower(s)"),
                        IndexColumn::expression("(a + b)"),
                    ],
                ))
            }),
        ),
        case(
            "pg.index_change_same_name",
            t(|t| t.index(Index::new("t_i", [IndexColumn::column("a")]))),
            t(|t| t.index(Index::new("t_i", [IndexColumn::column("b")]).unique())),
        ),
        case(
            "pg.index_drop",
            t(|t| t.index(Index::new("t_i", [IndexColumn::column("a")]))),
            t(|t| t),
        ),
        case(
            "pg.index_rename_resolver",
            t(|t| t.index(Index::new("t_i", [IndexColumn::column("a")]))),
            t(|t| t.index(Index::new("t_j", [IndexColumn::column("a")]))),
        )
        .resolver(&[("index", "t_j", "t_i")]),
        case("pg.fk_add", fk(base_fk()).tap_drop_fk(), fk(base_fk())),
        case("pg.fk_drop", fk(base_fk()), fk(base_fk()).tap_drop_fk()),
        // two unique constraints on the same columns (or one equal to the primary key): CREATE TABLE keeps one
        case(
            "pg.unique_duplicate_same_columns",
            t(|t| t.unique(Unique::new(["a"]).named("u1"))),
            t(|t| {
                t.unique(Unique::new(["a"]).named("u1"))
                    .unique(Unique::new(["a"]).named("u2"))
            }),
        ),
        case(
            "pg.unique_same_as_primary_key",
            t(|t| t),
            t(|t| t.unique(Unique::new(["id"]).named("t_id_uq"))),
        ),
        case(
            "pg.fk_actions",
            fk(base_fk()),
            fk(base_fk()
                .on_delete(ReferentialAction::SetNull)
                .on_update(ReferentialAction::Cascade)),
        ),
        case(
            "pg.fk_restrict_set_default",
            fk(base_fk()),
            fk(base_fk()
                .on_delete(ReferentialAction::Restrict)
                .on_update(ReferentialAction::SetDefault)),
        ),
        case(
            "pg.fk_deferrable",
            fk(base_fk()),
            fk(base_fk().deferrable(Deferral::InitiallyDeferred)),
        ),
        case(
            "pg.fk_deferrable_immediate",
            fk(base_fk().deferrable(Deferral::InitiallyDeferred)),
            fk(base_fk().deferrable(Deferral::InitiallyImmediate)),
        ),
        case(
            "pg.fk_retarget_unique",
            fk(base_fk()),
            fk(ForeignKey::new(["px"], public("p"), ["x"]).named("c_px_fkey")),
        ),
        case(
            "pg.fk_composite",
            composite(fk(base_fk())),
            composite(fk(ForeignKey::new(["px", "py"], public("p"), ["id", "x"]))),
        ),
        // the referenced unique key is rebuilt: the foreign key must be dropped first and added back
        case(
            "pg.fk_referenced_unique_changes",
            fk(ForeignKey::new(["px"], public("p"), ["x"])),
            {
                let mut m = fk(ForeignKey::new(["px"], public("p"), ["x"]));
                m.tables[0].uniques[0].nulls_not_distinct = true;
                m
            },
        ),
        case("pg.fk_referenced_pk_retyped", fk(base_fk()), {
            let mut m = fk(base_fk());
            m.tables[0].columns[0].ty = SqlType::BigInt;
            m.tables[1]
                .columns
                .iter_mut()
                .filter(|c| c.name == "px")
                .for_each(|c| c.ty = SqlType::BigInt);
            m
        }),
    ]);
}

trait TapDropFk {
    fn tap_drop_fk(self) -> Self;
}

impl TapDropFk for Model {
    fn tap_drop_fk(mut self) -> Self {
        for t in &mut self.tables {
            t.foreign_keys.clear();
        }
        self
    }
}

// ---- raw objects -------------------------------------------------------------------------------------------------

#[test]
fn pg_raw_objects() {
    let t = || id_table("t").column(int("a"));
    let trig_fn = |body: &str| {
        SqlObject::new(
            public("t_trg_fn"),
            SqlObjectKind::Function,
            format!("CREATE FUNCTION public.t_trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := {body}; RETURN NEW; END $$"),
        )
        .drop_sql("DROP FUNCTION public.t_trg_fn()")
    };
    let trig = SqlObject::new(
        public("t_trg"),
        SqlObjectKind::Trigger,
        "CREATE TRIGGER t_trg BEFORE INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION public.t_trg_fn()",
    )
    .drop_sql("DROP TRIGGER t_trg ON public.t")
    .depends_on([public("t"), public("t_trg_fn")]);
    let chain = |body: &str| {
        model([t()])
            .with_object(trig_fn(body))
            .with_object(trig.clone())
    };
    let ext = SqlObject::new(
        public("citext"),
        SqlObjectKind::Extension,
        "CREATE EXTENSION citext",
    )
    .drop_sql("DROP EXTENSION citext");
    let grant = SqlObject::new(
        public("t_grant"),
        SqlObjectKind::Grant,
        "GRANT SELECT ON public.t TO PUBLIC",
    )
    .drop_sql("REVOKE SELECT ON public.t FROM PUBLIC")
    .depends_on([public("t")]);
    // a view on a view on the table: retyping a column rebuilds both, in dependency order
    let v2 = |v1_sql: &str| {
        model([t()])
            .with_object(
                SqlObject::new(public("v1"), SqlObjectKind::View, v1_sql)
                    .drop_sql("DROP VIEW public.v1")
                    .depends_on([public("t")]),
            )
            .with_object(
                SqlObject::new(
                    public("v2"),
                    SqlObjectKind::View,
                    "CREATE VIEW public.v2 AS SELECT a FROM public.v1",
                )
                .drop_sql("DROP VIEW public.v2")
                .depends_on([public("v1")]),
            )
    };
    let retyped = |m: Model| {
        let mut m = m;
        m.tables[0].columns[1].ty = SqlType::BigInt;
        m
    };
    let with_default_fn = |body: usize, drop: &str| {
        let mut f = func("f", body);
        f.drop = Some(drop.to_owned());
        model([id_table("t").column(int("a").default_sql("public.f()"))]).with_object(f)
    };
    run(vec![
        case(
            "pg.raw_function_create",
            model([t()]),
            model([t()]).with_object(func("f", 1)),
        ),
        case(
            "pg.raw_function_change",
            model([t()]).with_object(func("f", 1)),
            model([t()]).with_object(func("f", 2)),
        ),
        case(
            "pg.raw_function_drop",
            model([t()]).with_object(func("f", 1)),
            model([t()]),
        ),
        case("pg.raw_trigger_chain_create", model([t()]), chain("1")),
        case(
            "pg.raw_trigger_chain_change_function",
            chain("1"),
            chain("2"),
        ),
        case(
            "pg.raw_trigger_chain_drop_with_table",
            chain("1"),
            model([]),
        ),
        case(
            "pg.raw_view_create",
            model([t()]),
            model([t()]).with_object(view("tv", "t")),
        ),
        case(
            "pg.raw_view_on_dropped_table",
            model([t(), id_table("k")]).with_object(view("tv", "t")),
            model([id_table("k")]),
        ),
        case(
            "pg.raw_view_retype_column",
            v2("CREATE VIEW public.v1 AS SELECT a FROM public.t"),
            retyped(v2("CREATE VIEW public.v1 AS SELECT a FROM public.t")),
        ),
        case(
            "pg.raw_view_drop_column",
            v2("CREATE VIEW public.v1 AS SELECT id AS a FROM public.t"),
            {
                let mut m = v2("CREATE VIEW public.v1 AS SELECT id AS a FROM public.t");
                m.tables[0].columns.truncate(1);
                m
            },
        ),
        case(
            "pg.raw_extension_and_custom_type",
            model([]),
            model([id_table("t").column(Column::new("ci", SqlType::Custom("citext".into())))])
                .with_object(ext.clone()),
        ),
        case(
            "pg.raw_grant",
            model([t()]),
            model([t()]).with_object(grant.clone()),
        ),
        case(
            "pg.raw_grant_revoked",
            model([t()]).with_object(grant),
            model([t()]),
        ),
        // a function used by a column default whose body changes: dropping it is blocked by the default
        case(
            "pg.raw_function_used_by_default_changes",
            with_default_fn(1, "DROP FUNCTION public.f()"),
            with_default_fn(2, "DROP FUNCTION public.f()"),
        ),
        // the same with `CASCADE`: the default must not be lost silently
        case(
            "pg.raw_function_cascade_used_by_default_changes",
            with_default_fn(1, "DROP FUNCTION public.f() CASCADE"),
            with_default_fn(2, "DROP FUNCTION public.f() CASCADE"),
        ),
    ]);
}

// ---- ordering and dependencies -----------------------------------------------------------------------------------

#[test]
fn pg_ordering_adversarial() {
    let hub = || {
        id_table("hub")
            .column(int("x").not_null())
            .unique(Unique::new(["x"]))
    };
    let spoke = |n: &str| {
        id_table(n)
            .column(int("hub_id"))
            .column(int("hub_x"))
            .foreign_key(ForeignKey::new(["hub_id"], public("hub"), ["id"]))
            .foreign_key(
                ForeignKey::new(["hub_x"], public("hub"), ["x"])
                    .on_delete(ReferentialAction::Cascade),
            )
    };
    let spoke_free = |n: &str| id_table(n).column(int("hub_id")).column(int("hub_x"));
    let three = |n: usize| {
        let names = ["ca", "cb", "cc"];
        (0..n).map(move |i| {
            id_table(names[i])
                .column(int("next"))
                .foreign_key(ForeignKey::new(
                    ["next"],
                    public(names[(i + 1) % n]),
                    ["id"],
                ))
        })
    };
    // enum dropped while the column that used it becomes text
    let enum_col = Model::new()
        .with_enum(mood_enum(&["a", "b"]))
        .with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal("a")));
    let text_col =
        model([id_table("t").column(Column::new("m", SqlType::Text).default_literal("a"))]);
    // rename + retype the same column
    let rr_old = model([id_table("t")
        .column(int("a").default_literal(1_i64))
        .check(Check::new("t_a_ck", "a > 0"))]);
    let rr_new = model([id_table("t")
        .column(
            Column::new("b", SqlType::BigInt)
                .renamed_from("a")
                .default_literal(2_i64),
        )
        .check(Check::new("t_a_ck", "b > 0"))]);
    // FK to a renamed table's renamed column
    let fk_old = model([
        id_table("org")
            .column(int("code").not_null())
            .unique(Unique::new(["code"])),
        id_table("member")
            .column(int("org_code"))
            .foreign_key(ForeignKey::new(["org_code"], public("org"), ["code"])),
    ]);
    let fk_new = model([
        id_table("company")
            .column(int("ref").not_null().renamed_from("code"))
            .unique(Unique::new(["ref"]))
            .renamed_from("org"),
        id_table("member").column(int("org_code")).foreign_key(
            ForeignKey::new(["org_code"], public("company"), ["ref"]).named("member_org_code_fkey"),
        ),
    ]);
    run(vec![
        case(
            "pg.drop_table_referenced_from_several",
            model([hub(), spoke("s1"), spoke("s2"), spoke("s3")]),
            model([spoke_free("s1"), spoke_free("s2"), spoke_free("s3")]),
        ),
        case(
            "pg.drop_hub_and_spokes_together",
            model([hub(), spoke("s1"), spoke("s2"), id_table("k")]),
            model([id_table("k")]),
        ),
        case(
            "pg.drop_enum_used_by_retyped_column",
            enum_col.clone(),
            text_col.clone(),
        ),
        case("pg.create_enum_for_retyped_column", text_col, enum_col),
        case("pg.rename_and_retype_same_column", rr_old, rr_new),
        case("pg.fk_to_renamed_tables_renamed_column", fk_old, fk_new),
        case(
            "pg.cycle_of_three_created_together",
            model([id_table("k")]),
            model(three(3).chain([id_table("k")])),
        ),
        case(
            "pg.cycle_of_three_dropped_together",
            model(three(3).chain([id_table("k")])),
            model([id_table("k")]),
        ),
        case("pg.cycle_of_three_renamed", model(three(3)), {
            let mut m = model(three(3));
            m.tables[0].name = public("ra");
            m.tables[0].renamed_from = Some("ca".into());
            for t in &mut m.tables {
                for f in &mut t.foreign_keys {
                    if f.references == public("ca") {
                        f.references = public("ra");
                    }
                }
            }
            m
        }),
        case(
            "pg.raw_object_on_dropped_table",
            model([id_table("t"), id_table("k")])
                .with_object(view("tv", "t"))
                .with_object(
                    SqlObject::new(
                        public("tv2"),
                        SqlObjectKind::View,
                        "CREATE VIEW public.tv2 AS SELECT * FROM public.tv",
                    )
                    .drop_sql("DROP VIEW public.tv2")
                    .depends_on([public("tv")]),
                ),
            model([id_table("k")]),
        ),
        // the name of a dropped relation (sequence, table, index) reused by a created one in the same migration
        case(
            "pg.sequence_name_reused_by_table",
            Model::new().with_sequence(Sequence::new(public("thing"))),
            model([id_table("thing")]),
        ),
        case(
            "pg.table_name_reused_by_sequence",
            model([id_table("thing")]),
            Model::new().with_sequence(Sequence::new(public("thing"))),
        ),
        case(
            "pg.index_name_of_dropped_table_reused",
            model([
                id_table("a")
                    .column(int("x"))
                    .index(Index::new("shared_idx", [IndexColumn::column("x")])),
                id_table("b").column(int("y")),
            ]),
            model([id_table("b")
                .column(int("y"))
                .index(Index::new("shared_idx", [IndexColumn::column("y")]))]),
        ),
        // a lookup table replaced by an enum of the same name (the table's row type holds the name)
        case(
            "pg.table_replaced_by_enum_same_name",
            model([id_table("status"), id_table("t")]),
            Model::new()
                .with_enum(Enum::new(public("status"), ["a"]))
                .with_table(id_table("t")),
        ),
        case(
            "pg.enum_replaced_by_table_same_name",
            Model::new()
                .with_enum(Enum::new(public("status"), ["a"]))
                .with_table(id_table("t")),
            model([id_table("status"), id_table("t")]),
        ),
        // table renamed: its unique key is renamed automatically onto a name an index that is being dropped holds
        case(
            "pg.auto_constraint_rename_onto_dropped_index_name",
            model([id_table("t")
                .column(int("a"))
                .column(int("b"))
                .unique(Unique::new(["a"]))
                .index(Index::new("t2_a_key", [IndexColumn::column("b")]))]),
            model([{
                let mut t = Table::new(public("t2"))
                    .column(int("id").not_null())
                    .primary_key(PrimaryKey::new(["id"]))
                    .column(int("a"))
                    .column(int("b"))
                    .unique(Unique::new(["a"]));
                t.renamed_from = Some("t".into());
                t
            }]),
        ),
        // an index renamed (resolver) onto the name of another table's index that is dropped in the same migration
        case(
            "pg.index_rename_onto_dropped_index_name",
            model([
                id_table("a")
                    .column(int("x"))
                    .index(Index::new("i1", [IndexColumn::column("x")])),
                id_table("b")
                    .column(int("y"))
                    .index(Index::new("i2", [IndexColumn::column("y")])),
            ]),
            model([
                id_table("a").column(int("x")),
                id_table("b")
                    .column(int("y"))
                    .index(Index::new("i1", [IndexColumn::column("y")])),
            ]),
        )
        .resolver(&[("index", "i1", "i2")]),
    ]);
}

// ---- renames: expressions that mention a renamed column ----------------------------------------------------------

#[test]
fn pg_rename_column_expressions() {
    let with = |col: &str, check: &str, other: Option<&str>| {
        let mut c = int(col);
        if col == "b" {
            c = c.renamed_from("a");
        }
        let mut t = id_table("t").column(c);
        if let Some(o) = other {
            t = t.column(int(o));
        }
        model([t.check(Check::new("t_ck", check))])
    };
    let lit = |col: &str, check: &str| {
        let mut t = id_table("t").column(Column::new(col, SqlType::Text));
        if col == "b" {
            t.columns[1].renamed_from = Some("a".into());
        }
        model([t.check(Check::new("t_ck", check))])
    };
    run(vec![
        // `"A"` is another column: the old check is not about `a`, so it must be rebuilt
        case(
            "pg.rename_check_quoted_other_column",
            with("a", "\"A\" > 0", Some("A")),
            with("b", "\"b\" > 0", Some("A")),
        ),
        // a string literal holding the column name is data, not a reference
        case(
            "pg.rename_check_string_literal",
            lit("a", "a <> 'a'"),
            lit("b", "b <> 'b'"),
        ),
        case(
            "pg.rename_check_unquoted_and_quoted",
            with("a", "a > 0 AND \"a\" < 10", None),
            with("b", "b > 0 AND b < 10", None),
        ),
        // the same schema spelled differently: nothing to do
        case(
            "pg.same_schema_other_spelling",
            with("a", "a > 0", None),
            with("a", "(A>0)", None),
        )
        .expect(Expect::Nothing),
        case(
            "pg.rename_check_qualified",
            with("a", "t.a > 0", None),
            with("b", "t.b > 0", None),
        ),
        case(
            "pg.rename_check_cast",
            with("a", "a::text <> ''", None),
            with("b", "b::text <> ''", None),
        ),
        case(
            "pg.rename_index_expression_and_predicate",
            model(
                [id_table("t").column(Column::new("a", SqlType::Text)).index(
                    Index::new("t_i", [IndexColumn::expression("lower(a)")])
                        .where_clause("a IS NOT NULL"),
                )],
            ),
            model([id_table("t")
                .column(Column::new("b", SqlType::Text).renamed_from("a"))
                .index(
                    Index::new("t_i", [IndexColumn::expression("lower(b)")])
                        .where_clause("b IS NOT NULL"),
                )]),
        ),
        case(
            "pg.rename_generated_base",
            model([id_table("t")
                .column(int("a"))
                .column(int("g").generated_always_as("a * 2"))]),
            model([id_table("t")
                .column(int("b").renamed_from("a"))
                .column(int("g").generated_always_as("b * 2"))]),
        ),
    ]);
}

// ---- EnumValueUsed: a use it misses must fail loudly, never silently -----------------------------------------------

#[test]
fn pg_enum_value_used_never_silent() {
    let e = |labels: &[&str]| Model::new().with_enum(mood_enum(labels));
    let ab = &["a", "b"][..];
    let abc = &["a", "b", "c"][..];
    let gen_col = |labels: &[&str], with_gen: bool| {
        let mut t = id_table("t").column(Column::new("m", ty_mood()));
        if with_gen {
            t = t.column(Column::new("is_c", SqlType::Boolean).generated_always_as("m = 'c'"));
        }
        e(labels).with_table(t)
    };
    let text_default = |labels: &[&str], with_default: bool| {
        let mut c = Column::new("note", SqlType::Text);
        if with_default {
            c = c.default_sql("('c'::public.mood)::text");
        }
        e(labels).with_table(id_table("t").column(c))
    };
    let cast_check = |labels: &[&str], with_check: bool| {
        let mut t = id_table("t").column(Column::new("note", SqlType::Text));
        if with_check {
            t = t.check(Check::new(
                "t_ck",
                "note IS DISTINCT FROM ('c'::public.mood)::text",
            ));
        }
        e(labels).with_table(t)
    };
    let raw_no_dep = |labels: &[&str], with: bool| {
        let m = e(labels).with_table(id_table("t"));
        if with {
            m.with_object(
                SqlObject::new(
                    public("cview"),
                    SqlObjectKind::View,
                    "CREATE VIEW public.cview AS SELECT 'c'::public.mood AS m",
                )
                .drop_sql("DROP VIEW public.cview"),
            )
        } else {
            m
        }
    };
    run(vec![
        case(
            "pg.enum_used_generated",
            gen_col(ab, false),
            gen_col(abc, true),
        )
        .expect(Expect::LoudOrSame),
        case(
            "pg.enum_used_text_default_cast",
            text_default(ab, false),
            text_default(abc, true),
        )
        .expect(Expect::LoudOrSame),
        case(
            "pg.enum_used_check_without_enum_column",
            cast_check(ab, false),
            cast_check(abc, true),
        )
        .expect(Expect::LoudOrSame),
        case(
            "pg.enum_used_raw_without_depends_on",
            raw_no_dep(ab, false),
            raw_no_dep(abc, true),
        )
        .expect(Expect::LoudOrSame),
        // the documented way out: two migrations
        case(
            "pg.enum_used_in_second_migration",
            e(abc).with_table(id_table("t").column(Column::new("m", ty_mood()))),
            e(abc)
                .with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal("c"))),
        ),
    ]);
}

// ---- hostile names -----------------------------------------------------------------------------------------------

#[test]
fn pg_hostile_names_are_quoted() {
    let names = [
        "a\"b",
        "x'; DROP TABLE t; --",
        "Ñandú 🦀",
        "select",
        "e\u{301}",
        "UPPER",
        "\u{202e}rtl",
    ];
    let build = |suffix: &str| {
        let mut m = Model::new()
            .with_schema(format!("sch {suffix}\""))
            .with_enum(Enum::new(
                public(&format!("en\"{suffix}")),
                ["it's", "\"q\"", "✓"],
            ));
        for (i, n) in names.iter().enumerate() {
            let tn = format!("{n}{suffix}");
            let mut t = Table::new(ObjectName::new(
                if i % 2 == 0 {
                    "public".to_owned()
                } else {
                    format!("sch {suffix}\"")
                },
                tn.clone(),
            ))
            .column(Column::new(format!("{n}id"), SqlType::Integer).not_null())
            .column(
                Column::new(
                    format!("{n}e"),
                    SqlType::Enum(public(&format!("en\"{suffix}"))),
                )
                .default_literal("it's"),
            )
            .primary_key(PrimaryKey::new([format!("{n}id")]))
            .index(Index::new(
                format!("{n}{suffix}_idx"),
                [IndexColumn::column(format!("{n}e"))],
            ));
            t = t.unique(Unique::new([format!("{n}e"), format!("{n}id")]));
            m = m.with_table(t);
        }
        m
    };
    let one = build("1");
    let mut two = build("1");
    two.enums[0].values = vec!["✓".into(), "it's".into(), "\"q\"".into(), "new'".into()];
    run(vec![
        case("pg.hostile_names_create", model([]), one.clone()),
        case("pg.hostile_names_enum_recreate", one.clone(), two),
        case("pg.hostile_names_drop", one, model([])),
    ]);
}

// ---- seeded random evolution -------------------------------------------------------------------------------------

/// Random valid models evolved with random change kinds (hints and a scripted resolver for the renames), checked
/// step by step (A -> B) and as a chain (A -> B -> C -> D against empty -> D). Every distinct failure is listed.
#[test]
fn pg_random_evolution() {
    let Some(c) = container() else { return };
    let cases: usize = std::env::var("DIESEL_KIT_RANDOM_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(240);
    let results: Vec<(usize, Result<(), (String, String)>)> = std::thread::scope(|s| {
        let c = &c;
        let handles: Vec<_> = (0..6)
            .map(|w| {
                s.spawn(move || {
                    (w..cases)
                        .step_by(6)
                        .map(|i| (i, random_case(c, i)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    let mut by_sig: std::collections::BTreeMap<String, (usize, String)> =
        std::collections::BTreeMap::new();
    let mut failed = 0;
    for (i, r) in &results {
        if let Err((sig, detail)) = r {
            failed += 1;
            let e = by_sig
                .entry(sig.clone())
                .or_insert((0, format!("case {i}: {detail}")));
            e.0 += 1;
        }
    }
    eprintln!(
        "random evolution: {} cases, {failed} failed, {} distinct",
        results.len(),
        by_sig.len()
    );
    let cascades = generate_support::take_cascades();
    assert!(
        cascades.is_empty(),
        "diesel-kit emitted CASCADE: {cascades:?}"
    );
    known_failure("pg.random_evolution", || {
        if !by_sig.is_empty() {
            let report: Vec<String> = by_sig
                .iter()
                .map(|(sig, (n, ex))| {
                    format!(
                        "[{n}x] {sig}\n{}",
                        ex.chars().take(4000).collect::<String>()
                    )
                })
                .collect();
            panic!(
                "{} of {} random evolutions failed:\n{}",
                failed,
                results.len(),
                report.join("\n\n")
            );
        }
    });
}

/// One random case: a model and three successive mutations. The odd cases compare each step on its own, the even
/// ones the whole chain.
fn random_case(c: &str, i: usize) -> Result<(), (String, String)> {
    let mut g = Gen::new(0x5EED_0000_0000_0000 ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut models = vec![g.model()];
    let mut resolvers = vec![None];
    let mut logs = Vec::new();
    for _ in 0..3 {
        let mut next = models.last().unwrap().clone();
        clear_hints(&mut next);
        let mut tries = 0;
        let (log, script) = loop {
            let mut cand = next.clone();
            let (log, script) = g.mutate(&mut cand);
            tries += 1;
            if cand.validate().is_ok() {
                next = cand;
                break (log, script);
            }
            if tries > 20 {
                return Err((
                    "generator: no valid mutation".to_owned(),
                    format!("{:?}", cand.validate()),
                ));
            }
        };
        logs.push(log.join("; "));
        models.push(next);
        resolvers.push(Some(scripted(script)));
    }
    if models[0].validate().is_err() {
        return Ok(()); // the generator made an invalid start; counted by the offline suite
    }
    let fail = |f: Failure, what: &str| {
        let sig = signature(&f);
        if matches!(f, Failure::Plan(_, GenerateError::EnumValueUsed { .. })) {
            return Ok(()); // a legitimate refusal
        }
        Err((
            sig,
            format!("{what}; mutations: {logs:?}\n{}", describe(&f)),
        ))
    };
    if i % 2 == 1 {
        for k in 1..models.len() {
            let pair = [models[k - 1].clone(), models[k].clone()];
            let mut rs = [None, resolvers[k].clone()];
            if let Err(f) = differential(c, &pair, &mut rs) {
                return fail(f, &format!("step {k}"));
            }
        }
        Ok(())
    } else {
        match differential(c, &models, &mut resolvers) {
            Ok(_) => Ok(()),
            Err(f) => fail(f, "chain"),
        }
    }
}

// ---- the phases outside the 22: reused names and functions called by table items --------------------------------

#[test]
fn pg_reused_names_and_middle_phase() {
    let f = |body: usize| func("f", body);
    // a function called by a default, a check, an index expression and a generated column changes its body
    let callers = |body: usize| {
        model([id_table("t")
            .column(int("a").default_sql("public.f()"))
            .column(int("b"))
            .column(int("g").generated_always_as("b + public.f()"))
            .check(Check::new("t_ck", "b < public.f() + 100"))
            .index(Index::new(
                "t_i",
                [IndexColumn::expression("(b + public.f())")],
            ))
            .index(Index::new("t_p", [IndexColumn::column("b")]).where_clause("b > public.f()"))])
        .with_object(f(body))
    };
    // a lookup table referenced from two tables replaced by an enum of the same name
    let lookup = model([
        id_table("status"),
        id_table("a")
            .column(int("status_id"))
            .foreign_key(ForeignKey::new(["status_id"], public("status"), ["id"])),
        id_table("b")
            .column(int("status_id"))
            .foreign_key(ForeignKey::new(["status_id"], public("status"), ["id"])),
    ]);
    let as_enum = Model::new()
        .with_enum(Enum::new(public("status"), ["draft"]))
        .with_table(id_table("a").column(int("status_id")))
        .with_table(
            id_table("b")
                .column(int("status_id"))
                .column(Column::new("s", SqlType::Enum(public("status")))),
        );
    run(vec![
        case(
            "pg.mid_function_called_by_table_items",
            callers(1),
            callers(2),
        ),
        case("pg.mid_function_called_and_table_renamed", callers(1), {
            let mut m = callers(2);
            m.tables[0].name = public("t2");
            m.tables[0].renamed_from = Some("t".into());
            m
        }),
        case("pg.reused_table_name_with_incoming_fks", lookup, as_enum),
        case(
            "pg.reused_sequence_name_by_index",
            Model::new()
                .with_sequence(Sequence::new(public("t_b_idx")))
                .with_table(id_table("t").column(int("b"))),
            model([id_table("t")
                .column(int("b"))
                .index(Index::new("t_b_idx", [IndexColumn::column("b")]))]),
        ),
    ]);
}

// ---- data preservation: rows inserted into the old database survive wherever PostgreSQL can keep them ------------

/// What the old -> new migration must do to the rows.
enum Rows {
    /// The query returns exactly these rows.
    Keep(&'static [&'static str]),
    /// Applying the migration must fail (loudly, in PostgreSQL).
    Loud,
}

struct Data {
    id: &'static str,
    old: Model,
    new: Model,
    resolver: Option<Scripted>,
    seed: &'static str,
    query: &'static str,
    rows: Rows,
}

fn data(
    id: &'static str,
    old: Model,
    new: Model,
    seed: &'static str,
    query: &'static str,
    rows: Rows,
) -> Data {
    Data {
        id,
        old,
        new,
        resolver: None,
        seed,
        query,
        rows,
    }
}

fn check_data(c: &str, k: &Data) -> Result<(), String> {
    let first = generate::plan(None, &k.old, None)
        .map_err(|e| e.to_string())?
        .ok_or("old is empty")?;
    let mut r = k.resolver.clone();
    let step = generate::plan(
        Some(&first.snapshot),
        &k.new,
        r.as_mut().map(|r| r as &mut dyn generate::RenameResolver),
    )
    .map_err(|e| format!("generate failed: {e}"))?
    .ok_or("expected a migration, got None")?;
    generate_support::note_cascades(&step.changes);
    let seed = format!("{};", k.seed);
    let query = format!("{};", k.query);
    let got = generate_support::run_steps(c, &[&first.sql, &seed, &step.sql], &query);
    match (&k.rows, got) {
        (Rows::Keep(want), Ok(rows)) if rows == *want => Ok(()),
        (Rows::Keep(want), Ok(rows)) => Err(format!(
            "rows changed: expected {want:?}, got {rows:?}\n--- sql ---\n{}",
            step.sql
        )),
        (Rows::Keep(_), Err(e)) => Err(format!(
            "step {} failed: {}\n--- sql ---\n{}",
            e.step, e.error, step.sql
        )),
        (Rows::Loud, Err(e)) if e.step == 2 => Ok(()),
        (Rows::Loud, Err(e)) => Err(format!(
            "failed at step {} instead of the migration: {}",
            e.step, e.error
        )),
        (Rows::Loud, Ok(rows)) => Err(format!(
            "expected the migration to fail, it applied: {rows:?}\n{}",
            step.sql
        )),
    }
}

fn run_data(cases: Vec<Data>) {
    let Some(c) = container() else { return };
    let results: Vec<(&'static str, Result<(), String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = cases
            .chunks(cases.len().div_ceil(6).max(1))
            .map(|chunk| {
                let c = &c;
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|k| (k.id, check_data(c, k)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    for (id, r) in &results {
        if let Err(e) = r {
            eprintln!("FAILED {id}: {}", e.chars().take(3000).collect::<String>());
        }
    }
    for (id, r) in results {
        known_failure(id, || {
            if let Err(e) = r {
                panic!("{id}: {e}");
            }
        });
    }
    let cascades = generate_support::take_cascades();
    assert!(
        cascades.is_empty(),
        "diesel-kit emitted CASCADE: {cascades:?}"
    );
}

#[test]
fn pg_data_generated_columns_that_become_plain_keep_their_values() {
    let t = |cols: Vec<Column>| model([cols.into_iter().fold(id_table("t"), Table::column)]);
    let g = |e: &str| int("g").generated_always_as(e);
    let seed = "INSERT INTO public.t (id, a) VALUES (1, 5), (2, 7)";
    let q = "SELECT id || ':' || coalesce(g::text, 'null') FROM public.t ORDER BY id";
    let kept: &[&str] = &["1:10", "2:14"];
    let gen_enum = |labels: &[&str], generated: bool| {
        let mut c = Column::new("g", SqlType::Boolean);
        if generated {
            c = c.generated_always_as("m IS NOT NULL");
        }
        Model::new()
            .with_enum(mood_enum(labels))
            .with_table(id_table("t").column(Column::new("m", ty_mood())).column(c))
    };
    run_data(vec![
        data(
            "pg.data.generated_to_plain",
            t(vec![int("a"), g("a * 2")]),
            t(vec![int("a"), int("g")]),
            seed,
            q,
            Rows::Keep(kept),
        ),
        data(
            "pg.data.generated_to_plain_base_dropped",
            t(vec![int("a"), g("a * 2")]),
            t(vec![int("g")]),
            seed,
            q,
            Rows::Keep(kept),
        ),
        data(
            "pg.data.generated_to_plain_base_retyped",
            t(vec![int("a"), g("a * 2")]),
            t(vec![Column::new("a", SqlType::BigInt), int("g")]),
            seed,
            q,
            Rows::Keep(kept),
        ),
        data(
            "pg.data.generated_to_plain_own_retype",
            t(vec![int("a"), g("a * 2")]),
            t(vec![int("a"), Column::new("g", SqlType::BigInt)]),
            seed,
            q,
            Rows::Keep(kept),
        ),
        data(
            "pg.data.generated_to_plain_base_renamed",
            t(vec![int("a"), g("a * 2")]),
            t(vec![int("b").renamed_from("a"), int("g")]),
            seed,
            q,
            Rows::Keep(kept),
        ),
        data(
            "pg.data.generated_to_plain_enum_recreated",
            gen_enum(&["a", "b"], true),
            gen_enum(&["b", "a"], false),
            "INSERT INTO public.t (id, m) VALUES (1, 'a'), (2, NULL)",
            "SELECT id || ':' || coalesce(g::text, 'null') FROM public.t ORDER BY id",
            Rows::Keep(&["1:true", "2:false"]),
        ),
        // the generated column stays generated: recomputed, which is what the model says
        data(
            "pg.data.generated_recomputed_after_base_retype",
            t(vec![int("a"), g("a * 2")]),
            t(vec![
                Column::new("a", SqlType::BigInt),
                Column::new("g", SqlType::BigInt).generated_always_as("a * 2"),
            ]),
            seed,
            q,
            Rows::Keep(kept),
        ),
    ]);
}

#[test]
fn pg_data_renames_and_type_changes_keep_rows() {
    let t = |c: Column| model([id_table("t").column(c)]);
    let q = "SELECT id || ':' || coalesce(v::text, 'null') FROM public.t ORDER BY id";
    let qa = "SELECT id || ':' || coalesce(a::text, 'null') FROM public.t ORDER BY id";
    let v = |ty: SqlType| Column::new("v", ty);
    let with_enum = |c: Column| {
        Model::new()
            .with_enum(mood_enum(&["a", "b", "c"]))
            .with_table(id_table("t").column(c))
    };
    let parent_child = |parent: &str| {
        let mut p = id_table(parent).column(Column::new("name", SqlType::Text));
        if parent != "p" {
            p.renamed_from = Some("p".into());
        }
        model([
            p,
            id_table("c")
                .column(int("p_id"))
                .foreign_key(ForeignKey::new(["p_id"], public(parent), ["id"]).named("c_p_fk")),
        ])
    };
    let mut move_r = data(
        "pg.data.table_move_schema",
        Model::new()
            .with_schema("app")
            .with_table(id_table("t").column(int("a"))),
        Model::new().with_schema("app").with_table(
            Table::new(ObjectName::new("app", "t"))
                .column(int("id").not_null())
                .primary_key(PrimaryKey::new(["id"]))
                .column(int("a")),
        ),
        "INSERT INTO public.t VALUES (1, 5)",
        "SELECT id || ':' || a FROM app.t",
        Rows::Keep(&["1:5"]),
    );
    move_r.resolver = Some(Scripted::new(&[("table", "app.t", "public.t")]));
    run_data(vec![
        data(
            "pg.data.column_rename",
            t(int("a")),
            t(int("b").renamed_from("a")),
            "INSERT INTO public.t VALUES (1, 5)",
            "SELECT id || ':' || b FROM public.t",
            Rows::Keep(&["1:5"]),
        ),
        data(
            "pg.data.table_rename_with_children",
            parent_child("p"),
            parent_child("parent"),
            "INSERT INTO public.p VALUES (1, 'x'); INSERT INTO public.c VALUES (10, 1)",
            "SELECT c.id || ':' || p.name FROM public.c JOIN public.parent p ON p.id = c.p_id",
            Rows::Keep(&["10:x"]),
        ),
        move_r,
        data(
            "pg.data.int_to_bigint",
            t(int("a")),
            t(Column::new("a", SqlType::BigInt)),
            "INSERT INTO public.t VALUES (1, 2147483647)",
            qa,
            Rows::Keep(&["1:2147483647"]),
        ),
        data(
            "pg.data.int_to_text",
            t(int("a")),
            t(Column::new("a", SqlType::Text)),
            "INSERT INTO public.t VALUES (1, -5)",
            qa,
            Rows::Keep(&["1:-5"]),
        ),
        data(
            "pg.data.text_to_int",
            t(Column::new("a", SqlType::Text)),
            t(int("a")),
            "INSERT INTO public.t VALUES (1, '42'), (2, NULL)",
            qa,
            Rows::Keep(&["1:42", "2:null"]),
        ),
        data(
            "pg.data.text_to_int_bad_value",
            t(Column::new("a", SqlType::Text)),
            t(int("a")),
            "INSERT INTO public.t VALUES (1, 'forty')",
            qa,
            Rows::Loud,
        ),
        data(
            "pg.data.varchar_shrink_too_long",
            t(Column::new("a", SqlType::Varchar(Some(20)))),
            t(Column::new("a", SqlType::Varchar(Some(3)))),
            "INSERT INTO public.t VALUES (1, 'abcdef')",
            qa,
            Rows::Loud,
        ),
        data(
            "pg.data.numeric_to_int_rounds",
            t(Column::new(
                "a",
                SqlType::Numeric {
                    precision: Some(10),
                    scale: Some(2),
                },
            )),
            t(int("a")),
            "INSERT INTO public.t VALUES (1, 1.50), (2, -2.25)",
            qa,
            Rows::Keep(&["1:2", "2:-2"]),
        ),
        data(
            "pg.data.text_array_to_int_array",
            t(Column::new("a", SqlType::Text.array())),
            t(Column::new("a", SqlType::Integer.array())),
            "INSERT INTO public.t VALUES (1, '{1,2}')",
            qa,
            Rows::Keep(&["1:{1,2}"]),
        ),
        data(
            "pg.data.json_to_jsonb",
            t(Column::new("a", SqlType::Json)),
            t(Column::new("a", SqlType::Jsonb)),
            "INSERT INTO public.t VALUES (1, '{\"k\": [1, 2]}')",
            qa,
            Rows::Keep(&["1:{\"k\": [1, 2]}"]),
        ),
        data(
            "pg.data.text_to_enum",
            Model::new()
                .with_enum(mood_enum(&["a", "b", "c"]))
                .with_table(id_table("t").column(Column::new("v", SqlType::Text))),
            with_enum(v(ty_mood())),
            "INSERT INTO public.t VALUES (1, 'b')",
            q,
            Rows::Keep(&["1:b"]),
        ),
        data(
            "pg.data.enum_to_text",
            with_enum(v(ty_mood())),
            t(v(SqlType::Text)),
            "INSERT INTO public.t VALUES (1, 'c')",
            q,
            Rows::Keep(&["1:c"]),
        ),
        data(
            "pg.data.rename_and_retype",
            t(int("a")),
            t(Column::new("b", SqlType::BigInt).renamed_from("a")),
            "INSERT INTO public.t VALUES (1, 9)",
            "SELECT id || ':' || b FROM public.t",
            Rows::Keep(&["1:9"]),
        ),
    ]);
}

#[test]
fn pg_data_enums_keep_rows() {
    let m = |labels: &[&str]| {
        Model::new().with_enum(mood_enum(labels)).with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()).default_literal("a"))
                .column(Column::new("ms", ty_mood().array()))
                .check(Check::new("t_ck", "m <> 'b' OR id > 0"))
                .index(Index::new("t_p", [IndexColumn::column("id")]).where_clause("m = 'a'")),
        )
    };
    let seed = "INSERT INTO public.t VALUES (1, 'a', '{a,c}'), (2, 'c', '{}'), (3, 'b', NULL)";
    let q =
        "SELECT id || ':' || m || ':' || coalesce(ms::text, 'null') FROM public.t ORDER BY m, id";
    run_data(vec![
        data(
            "pg.data.enum_add_labels",
            m(&["a", "b", "c"]),
            m(&["z", "a", "b", "m", "c", "t"]),
            seed,
            q,
            Rows::Keep(&["1:a:{a,c}", "3:b:null", "2:c:{}"]),
        ),
        data(
            "pg.data.enum_reorder",
            m(&["a", "b", "c"]),
            m(&["c", "b", "a"]),
            seed,
            q,
            Rows::Keep(&["2:c:{}", "3:b:null", "1:a:{a,c}"]),
        ),
        data(
            "pg.data.enum_remove_unused_label",
            m(&["a", "b", "c", "d"]),
            m(&["a", "b", "c"]),
            seed,
            q,
            Rows::Keep(&["1:a:{a,c}", "3:b:null", "2:c:{}"]),
        ),
        // a row holds the removed label: the cast fails, loudly
        data(
            "pg.data.enum_remove_used_label",
            m(&["a", "b", "c"]),
            m(&["a", "b"]),
            seed,
            q,
            Rows::Loud,
        ),
    ]);
}

#[test]
fn pg_data_sequences_and_identity() {
    let s = |seq: Sequence| Model::new().with_sequence(seq);
    let base = || Sequence::new(public("s"));
    let used = "SELECT nextval('public.s'); SELECT nextval('public.s'); SELECT nextval('public.s')";
    let next = "SELECT nextval('public.s')";
    let ident = |ty: SqlType| {
        model([tb("t")
            .column(Column::new("id", ty).identity(IdentityKind::ByDefault))
            .primary_key(PrimaryKey::new(["id"]))
            .column(int("v"))])
    };
    run_data(vec![
        data(
            "pg.data.sequence_increment_keeps_value",
            s(base()),
            s(base().increment(2)),
            used,
            next,
            Rows::Keep(&["5"]),
        ),
        data(
            "pg.data.sequence_bounds_keep_value",
            s(base()),
            s(base().min_value(1).max_value(1000).cache(5)),
            used,
            next,
            Rows::Keep(&["4"]),
        ),
        data(
            "pg.data.sequence_start_keeps_value",
            s(base()),
            s(base().start(100)),
            used,
            next,
            Rows::Keep(&["4"]),
        ),
        // a used sequence whose value falls outside the new range: the migration fails, it does not restart
        data(
            "pg.data.sequence_used_out_of_new_range",
            s(base()),
            s(base().min_value(10).start(10)),
            used,
            next,
            Rows::Loud,
        ),
        data(
            "pg.data.sequence_used_to_descending",
            s(base()),
            s(base().increment(-1)),
            used,
            next,
            Rows::Loud,
        ),
        // an unused sequence moves to its new start, like a fresh one
        data(
            "pg.data.sequence_unused_restarts_at_new_start",
            s(base()),
            s(base().min_value(10).start(10)),
            "SELECT 1",
            next,
            Rows::Keep(&["10"]),
        ),
        data(
            "pg.data.identity_retype_keeps_rows_and_counter",
            ident(SqlType::Integer),
            ident(SqlType::BigInt),
            "INSERT INTO public.t (v) VALUES (1), (2)",
            "INSERT INTO public.t (v) VALUES (3) RETURNING id || ':' || v",
            Rows::Keep(&["3:3"]),
        ),
    ]);
}

#[test]
fn pg_data_functions_rebuilt_in_the_middle_keep_rows() {
    let m = |body: usize| {
        model([id_table("t")
            .column(int("a").default_sql("public.f()"))
            .column(int("b"))
            .check(Check::new("t_ck", "b < public.f() + 100"))])
        .with_object(func("f", body))
    };
    run_data(vec![data(
        "pg.data.function_rebuilt_keeps_rows",
        m(1),
        m(2),
        "INSERT INTO public.t (id, b) VALUES (1, 5)",
        "INSERT INTO public.t (id, b) VALUES (2, 6); SELECT id || ':' || a || ':' || b FROM public.t ORDER BY id",
        Rows::Keep(&["1:1:5", "2:2:6"]),
    )]);
}
