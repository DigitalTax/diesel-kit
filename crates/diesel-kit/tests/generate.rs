//! `generate` offline (issue #5, `docs/generate.md`): the change list (kinds, 22-phase order, renames, errors), the
//! rendered SQL, the files layer, determinism, and hostile input. The PostgreSQL differential is `generate_pg.rs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    clippy::match_wild_err_arm,
    reason = "tests"
)]

mod common;
mod generate_support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::known_failure;
use diesel_kit::Model;
use diesel_kit::generate::{
    self, AlwaysCreate, Change, GenerateError, RenameKind, RenameResolver, diff, render,
};
use diesel_kit::model::{
    Check, Column, Enum, ForeignKey, IdentityKind, Index, IndexColumn, ObjectName, PrimaryKey,
    Sequence, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::snapshot::Snapshot;
use generate_support::{Gen, Rng, Scripted, clear_hints, plan_chain, public, scripted};

// ---- helpers -----------------------------------------------------------------------------------------------------

fn int(n: &str) -> Column {
    Column::new(n, SqlType::Integer)
}

fn id_table(name: &str) -> Table {
    Table::new(public(name))
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]))
}

fn model(tables: impl IntoIterator<Item = Table>) -> Model {
    tables.into_iter().fold(Model::new(), Model::with_table)
}

fn mood() -> ObjectName {
    public("mood")
}

fn ty_mood() -> SqlType {
    SqlType::Enum(mood())
}

/// Every diff of this suite goes through here: nothing generated may use `CASCADE` (raw SQL aside).
fn checked(r: Result<Vec<Change>, GenerateError>) -> Result<Vec<Change>, GenerateError> {
    if let Ok(cs) = &r {
        let found = generate_support::cascade_statements(cs);
        assert!(found.is_empty(), "CASCADE emitted: {found:?}");
    }
    r
}

fn d(old: &Model, new: &Model) -> Result<Vec<Change>, GenerateError> {
    checked(diff(old, new, None))
}

fn dr(old: &Model, new: &Model, r: &mut Scripted) -> Result<Vec<Change>, GenerateError> {
    checked(diff(old, new, Some(r as &mut dyn RenameResolver)))
}

fn ok(old: &Model, new: &Model) -> Vec<Change> {
    d(old, new).unwrap_or_else(|e| panic!("diff failed: {e}"))
}

/// The variant name of a change (`CreateTable`, `RenameColumn`...).
fn kind(c: &Change) -> String {
    let s = format!("{c:?}");
    s.split(['(', ' ', '{']).next().unwrap().to_owned()
}

fn kinds(cs: &[Change]) -> Vec<String> {
    cs.iter().map(kind).collect()
}

fn has(cs: &[Change], k: &str) -> bool {
    cs.iter().any(|c| kind(c) == k)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("diesel-kit-generate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn folders(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

// ---- API and SQL text --------------------------------------------------------------------------------------------

#[test]
fn plan_is_none_when_nothing_changes() {
    let m = Model::new()
        .with_enum(Enum::new(mood(), ["a", "b"]))
        .with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal("a")));
    let first = generate::plan(None, &m, None).unwrap().unwrap();
    assert_eq!(
        generate::plan(Some(&first.snapshot), &m, None).unwrap(),
        None
    );
    // a snapshot read back from JSON compares the same
    let back = Snapshot::from_json(&first.snapshot.to_json().unwrap()).unwrap();
    assert_eq!(generate::plan(Some(&back), &m, None).unwrap(), None);
    // the empty schema against nothing
    assert_eq!(generate::plan(None, &Model::new(), None).unwrap(), None);
    // `renamed_from` left in place after the rename was generated is ignored
    let mut hinted = m.clone();
    hinted.tables[0].renamed_from = Some("old_t".into());
    hinted.tables[0].columns[1].renamed_from = Some("old_m".into());
    hinted.enums[0].renamed_from = Some("old_mood".into());
    assert_eq!(
        generate::plan(Some(&first.snapshot), &hinted, None).unwrap(),
        None
    );
}

#[test]
fn plan_validates_the_new_schema_and_chains_the_snapshot() {
    let bad = model([Table::new(public("t")).column(int("a")).column(int("a"))]);
    assert!(
        matches!(generate::plan(None, &bad, None), Err(GenerateError::Invalid(e)) if !e.is_empty())
    );
    let a = model([id_table("a")]);
    let b = model([id_table("a"), id_table("b")]);
    let ma = generate::plan(None, &a, None).unwrap().unwrap();
    let mb = generate::plan(Some(&ma.snapshot), &b, None)
        .unwrap()
        .unwrap();
    assert_eq!(ma.snapshot.prev_id, None);
    assert_eq!(
        mb.snapshot.prev_id.as_deref(),
        Some(ma.snapshot.id.as_str())
    );
    assert_eq!(mb.sql, render(&mb.changes));
    assert_eq!(mb.changes, ok(&a, &b));
}

#[test]
fn sql_layout_and_qualified_types() {
    let old = Model::new()
        .with_enum(Enum::new(mood(), ["a", "b"]))
        .with_table(
            id_table("t")
                .column(Column::new("m", SqlType::Text))
                .column(Column::new("ms", SqlType::Text.array())),
        );
    let new = Model::new()
        .with_enum(Enum::new(mood(), ["b", "a", "c"]))
        .with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()).default_literal("a"))
                .column(Column::new("ms", ty_mood().array()))
                .column(Column::new("n", ty_mood()))
                .index(Index::new("t_m_idx", [IndexColumn::column("m")])),
        )
        .with_table(id_table("u").column(Column::new("m", ty_mood().array())));
    let sql = render(&ok(&old, &new));
    assert!(!sql.contains("statement-breakpoint"), "{sql}");
    assert!(!sql.to_uppercase().contains("CONCURRENTLY"), "{sql}");
    for block in sql.split("\n\n") {
        assert!(
            block.trim_end().ends_with(';'),
            "block without `;`: {block:?}"
        );
        assert!(!block.trim().is_empty());
    }
    assert!(sql.ends_with(";\n"), "{sql:?}");
    // types are schema-qualified everywhere: column types, SET DATA TYPE and USING
    assert!(
        sql.contains("SET DATA TYPE \"public\".\"mood\" USING \"m\"::text::\"public\".\"mood\""),
        "{sql}"
    );
    assert!(
        sql.contains(
            "SET DATA TYPE \"public\".\"mood\"[] USING \"ms\"::text[]::\"public\".\"mood\"[]"
        ),
        "{sql}"
    );
    assert!(
        sql.contains("ADD COLUMN \"n\" \"public\".\"mood\""),
        "{sql}"
    );
    assert!(sql.contains("\"m\" \"public\".\"mood\"[]"), "{sql}");
    assert!(
        sql.contains("CREATE TYPE \"public\".\"mood\" AS ENUM ('b', 'a', 'c')"),
        "{sql}"
    );
    assert!(
        sql.contains("ALTER TYPE \"public\".\"mood\" RENAME TO \"mood__dk_old\""),
        "{sql}"
    );
    assert!(
        sql.contains("DROP TYPE \"public\".\"mood__dk_old\""),
        "{sql}"
    );
    // every table, enum, sequence and index name is schema-qualified, `public` included
    for line in sql.lines() {
        for kw in [
            "CREATE TABLE ",
            "DROP TABLE ",
            "ALTER TABLE ",
            "CREATE TYPE ",
            "ALTER TYPE ",
            "DROP TYPE ",
            "DROP INDEX ",
        ] {
            if let Some(rest) = line.strip_prefix(kw) {
                assert!(rest.starts_with("\"public\"."), "unqualified: {line}");
            }
        }
    }
}

/// `issue #5`: every change kind in the model gets a statement.
#[test]
fn every_change_kind_is_produced_and_rendered() {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut note = |cs: Vec<Change>| {
        for c in &cs {
            assert!(
                !render(std::slice::from_ref(c)).trim().is_empty(),
                "{c:?} renders nothing"
            );
            seen.insert(kind(c));
        }
    };
    let rich = |n: &str| {
        id_table(n)
            .column(int("a").default_literal(1_i64))
            .column(int("g").generated_always_as("a * 2"))
            .column(int("i").identity(IdentityKind::Always))
            .unique(Unique::new(["a"]))
            .check(Check::new(format!("{n}_ck"), "a > 0"))
            .index(Index::new(format!("{n}_idx"), [IndexColumn::column("a")]))
            .foreign_key(ForeignKey::new(["a"], public(n), ["id"]))
    };
    let f = |body: &str| {
        SqlObject::new(
            public("f"),
            SqlObjectKind::Function,
            format!("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT {body} $$"),
        )
        .drop_sql("DROP FUNCTION f()")
    };
    let old = Model::new()
        .with_schema("gone")
        .with_enum(Enum::new(mood(), ["a", "b"]))
        .with_enum(Enum::new(public("e2"), ["x", "y"]))
        .with_enum(Enum::new(public("e_old"), ["x"]))
        .with_sequence(Sequence::new(public("s")))
        .with_sequence(Sequence::new(public("s_gone")))
        .with_table(rich("t"))
        .with_table(id_table("gone_t"))
        .with_table(id_table("ren").column(int("old_c")))
        .with_object(f("1"));
    let t2 = id_table("t")
        .column(Column::new("a", SqlType::BigInt))
        .column(int("g"))
        .column(int("i").identity(IdentityKind::ByDefault))
        .column(int("new_c").not_null())
        .row_level_security();
    let mut t2 = t2;
    t2.primary_key = None;
    let t2 = t2
        .primary_key(PrimaryKey::new(["id"]).named("t_pk_other"))
        .unique(Unique::new(["a", "id"]).named("t_uq"))
        .check(Check::new("t_ck2", "a > 1"))
        .index(Index::new(
            "t_idx2",
            [IndexColumn::column("a"), IndexColumn::column("id")],
        ))
        .foreign_key(ForeignKey::new(["a"], public("u"), ["id"]));
    let mut ren2 = id_table("ren2").column(int("new_c").renamed_from("old_c"));
    ren2.renamed_from = Some("ren".into());
    let new = Model::new()
        .with_schema("fresh")
        .with_enum(Enum::new(mood(), ["b", "a"]))
        .with_enum(Enum::new(public("e2"), ["x", "m", "y"]))
        .with_enum(Enum::new(public("e_new"), ["x"]).renamed_from("e_old"))
        .with_enum(Enum::new(public("brand_new"), ["q"]))
        .with_sequence(Sequence::new(public("s")).increment(2))
        .with_sequence(Sequence::new(public("s_new")))
        .with_table(t2)
        .with_table(
            Table::new(public("u"))
                .column(Column::new("id", SqlType::BigInt).not_null())
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table(ren2)
        .with_object(f("2"));
    note(checked(diff(&old, &new, Some(&mut AlwaysCreate))).unwrap());
    // the rest: nullability, defaults, identity add/drop, drop expression, renames by resolver
    let a = model([id_table("t")
        .column(int("x"))
        .column(int("g").generated_always_as("x * 2"))
        .column(int("i").identity(IdentityKind::Always))
        .column(int("n").not_null().default_literal(1_i64))
        .row_level_security()
        .index(Index::new("i_old", [IndexColumn::column("x")]))]);
    let b = model([id_table("t")
        .column(int("x").default_literal(3_i64))
        .column(int("g"))
        .column(int("i"))
        .column(int("n").identity(IdentityKind::Always))
        .index(Index::new("i_new", [IndexColumn::column("x")]))]);
    let mut r = Scripted::new(&[("index", "i_new", "i_old")]);
    note(dr(&a, &b, &mut r).unwrap());
    let mut r = Scripted::new(&[("sequence", "public.s2", "public.s")]);
    note(
        dr(
            &Model::new().with_sequence(Sequence::new(public("s"))),
            &Model::new().with_sequence(Sequence::new(public("s2"))),
            &mut r,
        )
        .unwrap(),
    );
    note(ok(
        &model([id_table("t").column(int("x")).column(int("y"))]),
        &model([id_table("t").column(int("x").not_null())]),
    ));
    note(ok(
        &model([id_table("t")
            .check(Check::new("c", "id > 0"))
            .unique(Unique::new(["id"]))]),
        &model([id_table("t")]),
    ));
    let expected = [
        "CreateSchema",
        "DropSchema",
        "CreateEnum",
        "AddEnumValue",
        "RecreateEnum",
        "DropEnum",
        "RenameEnum",
        "CreateSequence",
        "AlterSequence",
        "RenameSequence",
        "DropSequence",
        "CreateTable",
        "DropTable",
        "RenameTable",
        "SetRowLevelSecurity",
        "AddColumn",
        "DropColumn",
        "RenameColumn",
        "AlterColumnType",
        "SetNotNull",
        "DropNotNull",
        "SetDefault",
        "DropDefault",
        "AddIdentity",
        "SetIdentity",
        "DropIdentity",
        "DropExpression",
        "AddPrimaryKey",
        "AddUnique",
        "AddCheck",
        "AddForeignKey",
        "DropConstraint",
        "RenameConstraint",
        "CreateIndex",
        "DropIndex",
        "RenameIndex",
        "CreateObject",
        "DropObject",
    ];
    let missing: Vec<&str> = expected
        .iter()
        .copied()
        .filter(|k| !seen.contains(*k))
        .collect();
    assert!(
        missing.is_empty(),
        "never produced: {missing:?} (seen {seen:?})"
    );
}

// ---- ordering ----------------------------------------------------------------------------------------------------

/// The phases of `docs/generate.md` a change may belong to, times ten: 1..=22 are the numbered phases; 35 drops reused
/// names (with the foreign keys that point at them) after the renames of tables, enums, sequences and columns; 37
/// renames constraints and indexes after them; 113/115/117 drop, create and re-attach (defaults) the raw objects that
/// table items call, after the column alterations; 85 is phase 8b (`DROP EXPRESSION` before a base column changes).
fn phases(c: &Change) -> &'static [u16] {
    match c {
        Change::DropObject(_) => &[10, 113, 190],
        Change::CreateSchema(_) => &[20],
        Change::RenameEnum { .. }
        | Change::RenameTable { .. }
        | Change::RenameSequence { .. }
        | Change::RenameColumn { .. } => &[30],
        Change::RenameConstraint { .. } | Change::RenameIndex { .. } => &[37],
        Change::CreateEnum(_) | Change::AddEnumValue { .. } | Change::RecreateEnum(_) => &[40],
        Change::CreateSequence(_) | Change::AlterSequence(_) => &[50],
        Change::CreateObject(_) => &[60, 115, 170],
        Change::DropConstraint { .. } => &[35, 70, 80],
        Change::DropIndex { .. } => &[35, 80],
        Change::DropColumn { .. } => &[90],
        Change::CreateTable(_) => &[100],
        Change::SetDefault { .. } => &[110, 117],
        Change::AlterColumnType { .. }
        | Change::SetNotNull { .. }
        | Change::DropNotNull { .. }
        | Change::DropDefault { .. }
        | Change::AddIdentity { .. }
        | Change::SetIdentity { .. }
        | Change::DropIdentity { .. } => &[110],
        // 8b: before the base column is dropped or retyped (85); otherwise with the column alterations
        Change::DropExpression { .. } => &[85, 110],
        Change::AddColumn { .. } => &[120],
        // a unique constraint that CREATE TABLE would merge is added right after the table
        Change::AddPrimaryKey { .. } | Change::AddUnique { .. } | Change::AddCheck { .. } => {
            &[100, 130]
        }
        Change::CreateIndex { .. } => &[140],
        Change::AddForeignKey { .. } => &[150],
        Change::SetRowLevelSecurity { .. } => &[160],
        Change::DropTable(_) => &[35, 180],
        Change::DropEnum(_) => &[35, 200],
        Change::DropSequence(_) => &[35, 210],
        Change::DropSchema(_) => &[220],
        _ => &[],
    }
}

/// The phase each change got (the lowest allowed one at or after the previous change's).
fn assign_phases(cs: &[Change]) -> Vec<u16> {
    let mut at = 0_u16;
    cs.iter()
        .map(|c| {
            let Some(p) = phases(c).iter().copied().find(|p| *p >= at) else {
                panic!("{c:?} comes after phase {at}:\n{}", render(cs));
            };
            at = p;
            p
        })
        .collect()
}

fn assert_phase_order(cs: &[Change]) {
    assign_phases(cs);
}

/// The phase of the first change matching `f`.
fn phase_of(cs: &[Change], f: impl Fn(&Change) -> bool) -> u16 {
    let ps = assign_phases(cs);
    let i = cs
        .iter()
        .position(f)
        .unwrap_or_else(|| panic!("not found in:\n{}", render(cs)));
    ps[i]
}

#[test]
fn reused_names_are_dropped_after_the_renames_and_before_constraint_renames() {
    // a lookup table replaced by an enum of the same name: the table (and the key pointing at it) go early
    let old = model([
        id_table("status"),
        id_table("t")
            .column(int("status_id"))
            .foreign_key(ForeignKey::new(["status_id"], public("status"), ["id"])),
    ]);
    let new = Model::new()
        .with_enum(Enum::new(public("status"), ["a"]))
        .with_table(id_table("t").column(int("status_id")));
    let cs = ok(&old, &new);
    assert_eq!(
        phase_of(&cs, |c| matches!(c, Change::DropTable(_))),
        35,
        "{}",
        render(&cs)
    );
    assert_eq!(
        phase_of(&cs, |c| matches!(c, Change::DropConstraint { .. })),
        35
    );
    assert_eq!(phase_of(&cs, |c| matches!(c, Change::CreateEnum(_))), 40);
    // a renamed table whose key is renamed onto the name of a dropped index: index drop (35) before the rename (37)
    let mut t2 = Table::new(public("t2"))
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]))
        .column(int("a"))
        .column(int("b"))
        .unique(Unique::new(["a"]));
    t2.renamed_from = Some("t".into());
    let old = model([id_table("t")
        .column(int("a"))
        .column(int("b"))
        .unique(Unique::new(["a"]))
        .index(Index::new("t2_a_key", [IndexColumn::column("b")]))]);
    let cs = ok(&old, &model([t2]));
    let drop = phase_of(&cs, |c| matches!(c, Change::DropIndex { .. }));
    let ren = phase_of(
        &cs,
        |c| matches!(c, Change::RenameConstraint { from, .. } if from == "t_a_key"),
    );
    let tren = phase_of(&cs, |c| matches!(c, Change::RenameTable { .. }));
    assert_eq!((tren, drop, ren), (30, 35, 37), "{}", render(&cs));
    // a sequence dropped and a table created with its name; and the other way round
    let seq = Model::new().with_sequence(Sequence::new(public("thing")));
    let tab = model([id_table("thing")]);
    let cs = ok(&seq, &tab);
    assert_eq!(
        phase_of(&cs, |c| matches!(c, Change::DropSequence(_))),
        35,
        "{}",
        render(&cs)
    );
    let cs = ok(&tab, &seq);
    assert_eq!(
        phase_of(&cs, |c| matches!(c, Change::DropTable(_))),
        35,
        "{}",
        render(&cs)
    );
    // a surviving user of the reused name: RenameConflict, not a broken migration
    let used = Model::new()
        .with_sequence(Sequence::new(public("thing")))
        .with_table(id_table("u").column(int("n").default_sql("nextval('public.thing')")));
    let mut new = used.clone();
    new.sequences.clear();
    new.tables[0].columns[1].default = None;
    let new = new.with_table(id_table("thing"));
    // the default goes away in the same migration: either planned or refused, never a broken order
    let r = d(&used, &new);
    assert!(
        matches!(r, Ok(_) | Err(GenerateError::RenameConflict(_))),
        "{r:?}"
    );
    // the default survives: the name cannot be freed early
    let mut keep = used.clone();
    keep.sequences.clear();
    let keep = keep.with_table(id_table("thing"));
    let r = d(&used, &keep);
    assert!(matches!(r, Err(GenerateError::RenameConflict(_))), "{r:?}");
}

#[test]
fn drop_expression_runs_before_its_base_changes() {
    let g = || int("g").generated_always_as("a * 2");
    let t = |cols: Vec<Column>| model([cols.into_iter().fold(id_table("t"), Table::column)]);
    let is_drop_expr =
        |c: &Change| matches!(c, Change::DropExpression { column, .. } if column == "g");
    // base dropped
    let cs = ok(&t(vec![int("a"), g()]), &t(vec![int("g")]));
    assert_eq!(phase_of(&cs, is_drop_expr), 85, "{}", render(&cs));
    let ex = cs.iter().position(is_drop_expr).unwrap();
    let drop = cs
        .iter()
        .position(|c| matches!(c, Change::DropColumn { column, .. } if column == "a"))
        .unwrap();
    assert!(ex < drop, "{}", render(&cs));
    assert!(
        !cs.iter()
            .any(|c| matches!(c, Change::DropColumn { column, .. } if column == "g")),
        "{}",
        render(&cs)
    );
    // base retyped
    let cs = ok(
        &t(vec![int("a"), g()]),
        &t(vec![Column::new("a", SqlType::BigInt), int("g")]),
    );
    let ex = cs.iter().position(is_drop_expr).unwrap();
    let ty = cs
        .iter()
        .position(|c| matches!(c, Change::AlterColumnType { column, .. } if column == "a"))
        .unwrap();
    assert!(ex < ty, "{}", render(&cs));
    assert_eq!(phase_of(&cs, is_drop_expr), 85, "{}", render(&cs));
    // the enum of the base recreated
    let e = |labels: &[&str], generated: bool| {
        let mut c = Column::new("g", SqlType::Boolean);
        if generated {
            c = c.generated_always_as("m IS NOT NULL");
        }
        Model::new()
            .with_enum(Enum::new(mood(), labels.iter().copied()))
            .with_table(id_table("t").column(Column::new("m", ty_mood())).column(c))
    };
    let cs = ok(&e(&["a", "b"], true), &e(&["b", "a"], false));
    let ex = cs.iter().position(is_drop_expr).unwrap();
    let ty = cs
        .iter()
        .position(|c| matches!(c, Change::AlterColumnType { column, .. } if column == "m"))
        .unwrap();
    assert!(ex < ty, "{}", render(&cs));
    assert!(
        !has(&cs, "AddColumn") && !has(&cs, "DropColumn"),
        "{}",
        render(&cs)
    );
    // the base does not change: phase 11, after the drop of an unrelated column (phase 9)
    let cs = ok(
        &t(vec![int("a"), g(), int("x")]),
        &t(vec![int("a"), int("g")]),
    );
    let ex = cs.iter().position(is_drop_expr).unwrap();
    let drop = cs
        .iter()
        .position(|c| matches!(c, Change::DropColumn { column, .. } if column == "x"))
        .unwrap();
    assert!(drop < ex, "{}", render(&cs));
    assert_eq!(phase_of(&cs, is_drop_expr), 110, "{}", render(&cs));
}

#[test]
fn functions_called_by_table_items_are_rebuilt_in_the_middle() {
    let f = |body: usize| {
        SqlObject::new(
            public("f"),
            SqlObjectKind::Function,
            format!("CREATE FUNCTION public.f() RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT {body} $$"),
        )
        .drop_sql("DROP FUNCTION public.f()")
    };
    let m = |body: usize| {
        model([id_table("t")
            .column(int("a").default_sql("public.f()"))
            .column(int("b"))
            .column(int("g").generated_always_as("b + f()"))
            .check(Check::new("t_ck", "b < f() + 100"))
            .index(Index::new("t_i", [IndexColumn::expression("(b + f())")]))])
        .with_object(f(body))
    };
    let cs = ok(&m(1), &m(2));
    let p = assign_phases(&cs);
    let at = |pred: &dyn Fn(&Change) -> bool| {
        p[cs.iter()
            .position(pred)
            .unwrap_or_else(|| panic!("{}", render(&cs)))]
    };
    assert_eq!(
        at(&|c| matches!(c, Change::DropDefault { .. })),
        110,
        "{}",
        render(&cs)
    );
    assert_eq!(
        at(&|c| matches!(c, Change::DropObject(_))),
        113,
        "{}",
        render(&cs)
    );
    assert_eq!(
        at(&|c| matches!(c, Change::CreateObject(_))),
        115,
        "{}",
        render(&cs)
    );
    assert_eq!(
        at(&|c| matches!(c, Change::SetDefault { .. })),
        117,
        "{}",
        render(&cs)
    );
    // the check, the index and the generated column are taken down before and put back after
    for k in ["DropConstraint", "DropIndex", "DropColumn"] {
        assert!(has(&cs, k), "{k}:\n{}", render(&cs));
    }
    assert!(at(&|c| matches!(c, Change::AddCheck { .. })) > 115);
    assert!(at(&|c| matches!(c, Change::CreateIndex { .. })) > 115);
    assert!(at(&|c| matches!(c, Change::AddColumn { .. })) > 115);
    // a function nobody calls stays in the early phases
    let lone = |body: usize| model([id_table("t")]).with_object(f(body));
    let cs = ok(&lone(1), &lone(2));
    assert_eq!(assign_phases(&cs), [10, 60], "{}", render(&cs));
    // nothing is ever dropped with CASCADE
    assert!(!render(&ok(&m(1), &m(2))).to_uppercase().contains("CASCADE"));
}

#[test]
fn changes_follow_the_22_phases() {
    let mut checked = 0;
    for i in 0..400_u64 {
        let mut g = Gen::new(0xA11CE ^ i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let a = g.model();
        let mut b = a.clone();
        let (_, script) = g.mutate(&mut b);
        if a.validate().is_err() || b.validate().is_err() {
            continue;
        }
        if let Ok(cs) = dr(&a, &b, &mut scripted(script)) {
            assert_phase_order(&cs);
            checked += 1;
        }
    }
    assert!(checked > 300, "only {checked} lists checked");
}

#[test]
fn inside_a_phase_items_are_sorted_by_name() {
    let names = ["zeta", "alpha", "Mid", "beta"];
    let new = names.iter().fold(Model::new(), |m, n| {
        m.with_table(id_table(n))
            .with_enum(Enum::new(public(&format!("e_{n}")), ["a"]))
    });
    let cs = ok(&Model::new(), &new);
    let tables: Vec<String> = cs
        .iter()
        .filter_map(|c| match c {
            Change::CreateTable(t) => Some(t.name.name.clone()),
            _ => None,
        })
        .collect();
    let enums: Vec<String> = cs
        .iter()
        .filter_map(|c| match c {
            Change::CreateEnum(e) => Some(e.name.name.clone()),
            _ => None,
        })
        .collect();
    let mut sorted = tables.clone();
    sorted.sort();
    assert_eq!(tables, sorted);
    let mut sorted = enums.clone();
    sorted.sort();
    assert_eq!(enums, sorted);
    let back = ok(&new, &Model::new());
    let drops: Vec<String> = back
        .iter()
        .filter_map(|c| match c {
            Change::DropTable(t) => Some(t.name.clone()),
            _ => None,
        })
        .collect();
    let mut sorted = drops.clone();
    sorted.sort();
    assert_eq!(drops, sorted);
}

#[test]
fn diff_is_deterministic_and_ignores_declaration_order() {
    for i in 0..200_u64 {
        let mut g = Gen::new(0xD37 ^ i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let a = g.model();
        let mut b = a.clone();
        let (_, script) = g.mutate(&mut b);
        if a.validate().is_err() || b.validate().is_err() {
            continue;
        }
        let one = dr(&a, &b, &mut scripted(script.clone()));
        assert_eq!(
            one,
            dr(&a, &b, &mut scripted(script.clone())),
            "#{i} not deterministic"
        );
        // the same models declared in another order
        let mut a2 = a.clone();
        let mut b2 = b.clone();
        for m in [&mut a2, &mut b2] {
            m.tables.reverse();
            m.enums.reverse();
            m.sequences.reverse();
            m.objects.reverse();
            m.schemas.reverse();
        }
        let two = dr(&a2, &b2, &mut scripted(script));
        assert_eq!(
            one.map(|c| render(&c)),
            two.map(|c| render(&c)),
            "#{i} depends on declaration order"
        );
    }
}

#[test]
fn foreign_keys_go_after_the_tables_they_need_and_cycles_work() {
    let cyc = |names: &[&str]| {
        model(names.iter().enumerate().map(|(i, n)| {
            id_table(n).column(int("next")).foreign_key(ForeignKey::new(
                ["next"],
                public(names[(i + 1) % names.len()]),
                ["id"],
            ))
        }))
    };
    let up = ok(&Model::new(), &cyc(&["c", "b", "a"]));
    let last_table = up
        .iter()
        .rposition(|c| matches!(c, Change::CreateTable(_)))
        .unwrap();
    let first_fk = up
        .iter()
        .position(|c| matches!(c, Change::AddForeignKey { .. }))
        .unwrap();
    assert!(last_table < first_fk, "{}", render(&up));
    assert_eq!(
        up.iter()
            .filter(|c| matches!(c, Change::AddForeignKey { .. }))
            .count(),
        3
    );
    // dropped together: the keys between them go first, then the tables
    let down = ok(&cyc(&["c", "b", "a"]), &Model::new());
    let first_table = down
        .iter()
        .position(|c| matches!(c, Change::DropTable(_)))
        .unwrap();
    let last_fk = down
        .iter()
        .rposition(|c| matches!(c, Change::DropConstraint { .. }))
        .unwrap();
    assert!(last_fk < first_table, "{}", render(&down));
}

// ---- raw objects -------------------------------------------------------------------------------------------------

fn raw(name: &str, create: &str, drop: Option<&str>, deps: &[&str]) -> SqlObject {
    let mut o = SqlObject::new(public(name), SqlObjectKind::Other, create)
        .depends_on(deps.iter().map(|d| public(d)));
    if let Some(d) = drop {
        o = o.drop_sql(d);
    }
    o
}

fn object_names(cs: &[Change], k: &str) -> Vec<String> {
    cs.iter()
        .filter_map(|c| match c {
            Change::CreateObject(o) if k == "create" => Some(o.name.name.clone()),
            Change::DropObject(o) if k == "drop" => Some(o.name.name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn raw_objects_follow_depends_on_both_ways() {
    let chain = |v: &str| {
        model([id_table("t")])
            .with_object(raw(
                "c3",
                &format!("CREATE c3 {v}"),
                Some("DROP c3"),
                &["c2"],
            ))
            .with_object(raw(
                "c1",
                &format!("CREATE c1 {v}"),
                Some("DROP c1"),
                &["t"],
            ))
            .with_object(raw(
                "c2",
                &format!("CREATE c2 {v}"),
                Some("DROP c2"),
                &["c1"],
            ))
    };
    let up = ok(&Model::new(), &chain("1"));
    assert_eq!(object_names(&up, "create"), ["c1", "c2", "c3"]);
    // a changed root recreates its dependents: drops in reverse, creates in order
    let mut changed = chain("1");
    changed
        .objects
        .iter_mut()
        .find(|o| o.name.name == "c1")
        .unwrap()
        .create = "CREATE c1 v2".into();
    let cs = ok(&chain("1"), &changed);
    assert_eq!(object_names(&cs, "drop"), ["c3", "c2", "c1"]);
    assert_eq!(object_names(&cs, "create"), ["c1", "c2", "c3"]);
    // a removed table takes its objects first
    let down = ok(&chain("1"), &Model::new());
    assert_eq!(object_names(&down, "drop"), ["c3", "c2", "c1"]);
    let last_object = down
        .iter()
        .rposition(|c| matches!(c, Change::DropObject(_)))
        .unwrap();
    let table = down
        .iter()
        .position(|c| matches!(c, Change::DropTable(_)))
        .unwrap();
    assert!(last_object < table, "{}", render(&down));
}

#[test]
fn raw_object_errors() {
    let base = model([id_table("t")]);
    // removed or changed without `drop`
    let no_drop = base.clone().with_object(raw("x", "CREATE x", None, &[]));
    assert!(
        matches!(d(&no_drop, &base), Err(GenerateError::MissingDropSql(n)) if n == public("x"))
    );
    let changed = base.clone().with_object(raw("x", "CREATE x v2", None, &[]));
    assert!(
        matches!(d(&no_drop, &changed), Err(GenerateError::MissingDropSql(n)) if n == public("x"))
    );
    // only the `drop` SQL changed: still recreated
    let a = base
        .clone()
        .with_object(raw("x", "CREATE x", Some("DROP x"), &[]));
    let b = base
        .clone()
        .with_object(raw("x", "CREATE x", Some("DROP x CASCADE"), &[]));
    assert_eq!(kinds(&ok(&a, &b)), ["DropObject", "CreateObject"]);
    // a loop
    let looped = base
        .clone()
        .with_object(raw("p", "CREATE p", Some("DROP p"), &["q"]))
        .with_object(raw("q", "CREATE q", Some("DROP q"), &["r"]))
        .with_object(raw("r", "CREATE r", Some("DROP r"), &["p"]))
        .with_object(raw("free", "CREATE free", Some("DROP free"), &[]));
    match d(&base, &looped) {
        Err(GenerateError::DependencyCycle(names)) => {
            let names: BTreeSet<ObjectName> = names.into_iter().collect();
            for n in ["p", "q", "r"] {
                assert!(names.contains(&public(n)), "{names:?}");
            }
            assert!(!names.contains(&public("free")), "{names:?}");
        }
        other => panic!("expected DependencyCycle, got {other:?}"),
    }
    // a self-dependency is not a loop
    let selfish = base
        .clone()
        .with_object(raw("s", "CREATE s", Some("DROP s"), &["s"]));
    assert!(d(&base, &selfish).is_ok());
}

/// A raw object that depends on a recreated raw object must be dropped too ("one that must be dropped without `drop`
/// SQL is an error"): `MissingDropSql`, not a migration that PostgreSQL refuses.
#[test]
fn dependent_of_a_recreated_object_without_drop_sql() {
    known_failure(
        "generate.dependent_of_recreated_object_without_drop",
        || {
            let m = |body: &str| {
                model([id_table("t")])
                    .with_object(raw(
                        "fn",
                        &format!("CREATE FUNCTION fn {body}"),
                        Some("DROP FUNCTION fn"),
                        &[],
                    ))
                    .with_object(raw("trg", "CREATE TRIGGER trg", None, &["t", "fn"]))
            };
            let r = d(&m("1"), &m("2"));
            assert!(
                matches!(r, Err(GenerateError::MissingDropSql(ref n)) if *n == public("trg")),
                "expected MissingDropSql(trg), got {:?}",
                r.map(|c| render(&c))
            );
        },
    );
}

// ---- renames -----------------------------------------------------------------------------------------------------

#[test]
fn hints_rename_tables_enums_and_columns() {
    let old = Model::new().with_enum(Enum::new(mood(), ["a"])).with_table(
        id_table("t")
            .column(Column::new("m", ty_mood()))
            .column(int("c")),
    );
    let mut t = Table::new(public("t2"))
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]))
        .column(Column::new("m", SqlType::Enum(public("feeling"))))
        .column(int("c2").renamed_from("c"));
    t.renamed_from = Some("t".into());
    let new = Model::new()
        .with_enum(Enum::new(public("feeling"), ["a"]).renamed_from("mood"))
        .with_table(t);
    let cs = ok(&old, &new);
    assert_eq!(
        kinds(&cs),
        [
            "RenameEnum",
            "RenameTable",
            "RenameColumn",
            "RenameConstraint"
        ],
        "{}",
        render(&cs)
    );
    assert!(cs.contains(&Change::RenameColumn {
        table: public("t2"),
        from: "c".into(),
        to: "c2".into()
    }));
    assert!(cs.contains(&Change::RenameConstraint {
        table: public("t2"),
        from: "t_pkey".into(),
        to: "t2_pkey".into()
    }));
    // the same through the resolver
    let mut bare = new.clone();
    clear_hints(&mut bare);
    let mut r = Scripted::new(&[
        ("enum", "public.feeling", "public.mood"),
        ("table", "public.t2", "public.t"),
        ("column", "c2", "c"),
    ]);
    assert_eq!(dr(&old, &bare, &mut r).unwrap(), cs);
    assert!(
        r.log.iter().any(|l| l == "column public.t2 c2 [\"c\"]"),
        "{:?}",
        r.log
    );
    assert!(
        !r.log.iter().any(|l| l.starts_with("constraint")),
        "constraints of a renamed table must not be asked: {:?}",
        r.log
    );
}

#[test]
fn a_renamed_table_keeps_identical_constraints_and_indexes() {
    let build = |n: &str| {
        Table::new(public(n))
            .column(Column::new("id", SqlType::BigInt).identity(IdentityKind::Always))
            .column(int("a"))
            .column(Column::new("p", SqlType::BigInt))
            .primary_key(PrimaryKey::new(["id"]))
            .unique(Unique::new(["a"]))
            .check(Check::new(format!("{n}_a_ck"), "a > 0"))
            .index(Index::new(format!("{n}_a_idx"), [IndexColumn::column("a")]))
            .foreign_key(ForeignKey::new(["p"], public(n), ["id"]))
    };
    let mut t2 = build("t2");
    t2.renamed_from = Some("t".into());
    let cs = ok(&model([build("t")]), &model([t2]));
    assert!(
        kinds(&cs).iter().all(|k| k.starts_with("Rename")),
        "only renames expected:\n{}",
        render(&cs)
    );
    for (from, to) in [
        ("t_pkey", "t2_pkey"),
        ("t_a_key", "t2_a_key"),
        ("t_p_fkey", "t2_p_fkey"),
        ("t_a_ck", "t2_a_ck"),
    ] {
        assert!(
            cs.contains(&Change::RenameConstraint {
                table: public("t2"),
                from: from.into(),
                to: to.into()
            }),
            "{from}: {}",
            render(&cs)
        );
    }
    assert!(cs.contains(&Change::RenameIndex {
        table: public("t2"),
        from: "t_a_idx".into(),
        to: "t2_a_idx".into()
    }));
}

#[test]
fn ambiguous_renames_list_every_candidate() {
    let old = Model::new()
        .with_enum(Enum::new(public("e1"), ["a"]))
        .with_table(id_table("a"))
        .with_table(id_table("b"))
        .with_table(id_table("keep").column(int("x")).column(int("y")));
    let new = Model::new()
        .with_enum(Enum::new(public("e2"), ["a"]))
        .with_table(id_table("c"))
        .with_table(id_table("d"))
        .with_table(id_table("keep").column(int("u")).column(int("v")));
    match d(&old, &new) {
        Err(GenerateError::AmbiguousRenames(list)) => {
            let got: BTreeSet<(String, Option<String>, String, Vec<String>)> = list
                .iter()
                .map(|a| {
                    (
                        a.kind.to_string(),
                        a.scope.clone(),
                        a.created.clone(),
                        a.candidates.clone(),
                    )
                })
                .collect();
            let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
            let want: BTreeSet<_> = [
                (
                    "enum".to_owned(),
                    None,
                    "public.e2".to_owned(),
                    s(&["public.e1"]),
                ),
                (
                    "table".to_owned(),
                    None,
                    "public.c".to_owned(),
                    s(&["public.a", "public.b"]),
                ),
                (
                    "table".to_owned(),
                    None,
                    "public.d".to_owned(),
                    s(&["public.a", "public.b"]),
                ),
                (
                    "column".to_owned(),
                    Some("public.keep".to_owned()),
                    "u".to_owned(),
                    s(&["x", "y"]),
                ),
                (
                    "column".to_owned(),
                    Some("public.keep".to_owned()),
                    "v".to_owned(),
                    s(&["x", "y"]),
                ),
            ]
            .into_iter()
            .collect();
            assert_eq!(got, want);
            assert!(list.iter().any(|a| a.kind == RenameKind::Table));
            let msg = GenerateError::AmbiguousRenames(list).to_string();
            for n in [
                "public.c",
                "public.d",
                "public.a",
                "public.b",
                "u",
                "x",
                "public.e2",
            ] {
                assert!(msg.contains(n), "{msg}");
            }
        }
        other => panic!("expected AmbiguousRenames, got {other:?}"),
    }
    // AlwaysCreate: create and drop, no error
    let cs = checked(diff(&old, &new, Some(&mut AlwaysCreate))).unwrap();
    assert!(
        has(&cs, "CreateTable")
            && has(&cs, "DropTable")
            && has(&cs, "AddColumn")
            && has(&cs, "DropColumn")
    );
    assert!(
        !kinds(&cs).iter().any(|k| k.starts_with("Rename")),
        "{}",
        render(&cs)
    );
    // creating alone, or dropping alone, is never ambiguous
    assert!(d(&old, &old.clone().with_table(id_table("z"))).is_ok());
    assert!(d(&old.clone().with_table(id_table("z")), &old).is_ok());
}

#[test]
fn moving_to_another_schema_needs_the_resolver() {
    let old = Model::new().with_schema("app").with_table(id_table("t"));
    let mut moved = Table::new(ObjectName::new("app", "t"))
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]));
    moved.renamed_from = Some("t".into()); // "in the same schema": app.t, which does not exist
    let new = Model::new().with_schema("app").with_table(moved);
    assert!(
        matches!(d(&old, &new), Err(GenerateError::AmbiguousRenames(l)) if l[0].candidates == ["public.t"])
    );
    let mut r = Scripted::new(&[("table", "app.t", "public.t")]);
    let cs = dr(&old, &new, &mut r).unwrap();
    assert!(
        cs.contains(&Change::RenameTable {
            from: public("t"),
            to: ObjectName::new("app", "t")
        }),
        "{cs:?}"
    );
    assert!(
        render(&cs).contains("ALTER TABLE \"public\".\"t\" SET SCHEMA \"app\""),
        "{}",
        render(&cs)
    );
}

#[test]
fn bad_resolver_answers_are_errors() {
    for (old, new) in [
        (model([id_table("a")]), model([id_table("b")])),
        (
            model([id_table("t").column(int("x"))]),
            model([id_table("t").column(int("y"))]),
        ),
        (
            model([id_table("t")
                .column(int("x"))
                .index(Index::new("i1", [IndexColumn::column("x")]))]),
            model([id_table("t")
                .column(int("x"))
                .index(Index::new("i2", [IndexColumn::column("x")]))]),
        ),
        (
            Model::new().with_sequence(Sequence::new(public("s1"))),
            Model::new().with_sequence(Sequence::new(public("s2"))),
        ),
        (
            Model::new().with_enum(Enum::new(public("e1"), ["a"])),
            Model::new().with_enum(Enum::new(public("e2"), ["a"])),
        ),
    ] {
        for bad in [1, 7, usize::MAX] {
            let mut r = Scripted {
                raw: Some(bad),
                ..Scripted::default()
            };
            match dr(&old, &new, &mut r) {
                Err(GenerateError::BadRenameAnswer(m)) => assert!(!m.is_empty()),
                other => panic!("answer {bad}: expected BadRenameAnswer, got {other:?}"),
            }
        }
    }
}

fn conflict(id: &str, old: &Model, new: &Model) {
    known_failure(id, || {
        let r = d(old, new);
        assert!(
            matches!(r, Err(GenerateError::RenameConflict(ref l)) if !l.is_empty()),
            "{id}: expected RenameConflict, got {:?}",
            r.map(|c| render(&c))
        );
    });
}

#[test]
fn renames_that_need_a_temporary_name_are_conflicts() {
    // table swap (same columns, so nothing else tells them apart)
    let t = |n: &str, from: Option<&str>| {
        let mut t = Table::new(public(n)).column(int("id").not_null());
        t.renamed_from = from.map(str::to_owned);
        t
    };
    let a = model([t("a", None), t("b", None)]);
    conflict(
        "generate.rename_conflict.table_swap",
        &a,
        &model([t("a", Some("b")), t("b", Some("a"))]),
    );
    // renamed onto a name that is dropped in the same migration
    conflict(
        "generate.rename_conflict.table_onto_dropped",
        &a,
        &model([t("b", Some("a"))]),
    );
    // enum swap
    let e = Model::new()
        .with_enum(Enum::new(public("e1"), ["a"]))
        .with_enum(Enum::new(public("e2"), ["a"]));
    let swapped = Model::new()
        .with_enum(Enum::new(public("e1"), ["a"]).renamed_from("e2"))
        .with_enum(Enum::new(public("e2"), ["a"]).renamed_from("e1"));
    conflict("generate.rename_conflict.enum_swap", &e, &swapped);
    let onto = Model::new().with_enum(Enum::new(public("e2"), ["a"]).renamed_from("e1"));
    conflict("generate.rename_conflict.enum_onto_dropped", &e, &onto);
    // column swap, and a column renamed onto a dropped column's name
    let c = model([id_table("t").column(int("x")).column(int("y"))]);
    let cswap = model([id_table("t")
        .column(int("y").renamed_from("x"))
        .column(int("x").renamed_from("y"))]);
    conflict("generate.rename_conflict.column_swap", &c, &cswap);
    let conto = model([id_table("t").column(int("y").renamed_from("x"))]);
    conflict("generate.rename_conflict.column_onto_dropped", &c, &conto);
}

#[test]
fn identical_definitions_are_offered_to_the_resolver_and_otherwise_rebuilt() {
    let old = model([id_table("t")
        .column(int("x"))
        .column(int("y"))
        .index(Index::new("i_old", [IndexColumn::column("x")]))
        .check(Check::new("c_old", "x > 0"))
        .unique(Unique::new(["y"]).named("u_old"))]);
    let new = model([id_table("t")
        .column(int("x"))
        .column(int("y"))
        .index(Index::new("i_new", [IndexColumn::column("x")]))
        .index(Index::new("i_other", [IndexColumn::column("y")]))
        .check(Check::new("c_new", "x > 0"))
        .unique(Unique::new(["y"]).named("u_new"))]);
    let mut r = Scripted::new(&[
        ("index", "i_new", "i_old"),
        ("constraint", "c_new", "c_old"),
        ("constraint", "u_new", "u_old"),
    ]);
    let cs = dr(&old, &new, &mut r).unwrap();
    let t = public("t");
    assert!(cs.contains(&Change::RenameIndex {
        table: t.clone(),
        from: "i_old".into(),
        to: "i_new".into()
    }));
    assert!(cs.contains(&Change::RenameConstraint {
        table: t.clone(),
        from: "c_old".into(),
        to: "c_new".into()
    }));
    assert!(cs.contains(&Change::RenameConstraint {
        table: t,
        from: "u_old".into(),
        to: "u_new".into()
    }));
    assert_eq!(
        kinds(&cs)
            .iter()
            .filter(|k| k.starts_with("Rename"))
            .count(),
        3,
        "{}",
        render(&cs)
    );
    assert!(has(&cs, "CreateIndex"), "i_other is new");
    // `i_other` has another definition: it is not offered `i_old`
    assert!(r.log.iter().all(|l| !l.contains("i_other")), "{:?}", r.log);
    // no resolver: drop and create, no error
    let cs = ok(&old, &new);
    assert!(
        !kinds(&cs).iter().any(|k| k.starts_with("Rename")),
        "{}",
        render(&cs)
    );
    assert!(
        has(&cs, "DropIndex")
            && has(&cs, "DropConstraint")
            && has(&cs, "AddCheck")
            && has(&cs, "AddUnique")
    );
}

// ---- renamed columns inside expressions --------------------------------------------------------------------------

/// Table `t` with column `a` (plus `extra`) and check `t_ck`; the new one has `a` renamed to `b`.
fn rename_case(extra: Option<&str>, old_check: &str, new_check: &str) -> Vec<Change> {
    let mk = |col: Column, check: &str| {
        let mut t = id_table("t").column(col);
        if let Some(x) = extra {
            t = t.column(int(x));
        }
        model([t.check(Check::new("t_ck", check))])
    };
    ok(
        &mk(int("a"), old_check),
        &mk(int("b").renamed_from("a"), new_check),
    )
}

#[test]
fn expressions_mentioning_a_renamed_column_are_not_rebuilt() {
    for (old, new) in [
        ("a > 0", "b > 0"),
        ("\"a\" > 0", "b > 0"),
        ("A > 0", "\"b\" > 0"),
        (
            "a > 0 AND (a < 10 OR a IS NULL)",
            "b > 0 AND (b < 10 OR b IS NULL)",
        ),
        ("a::text <> ''", "b::text <> ''"),
        ("a <> 'a'", "b <> 'a'"),
        ("abs(a) > 0", "abs(b) > 0"),
        ("a + 1 > 0 -- a", "b + 1 > 0"),
    ] {
        let cs = rename_case(None, old, new);
        assert_eq!(
            kinds(&cs),
            ["RenameColumn"],
            "{old:?} -> {new:?}:\n{}",
            render(&cs)
        );
    }
    // a column named like a function, a type or a typed-literal prefix
    let special = |col: &str, to: &str, old: &str, new: &str, ty: SqlType| {
        let a = model([id_table("t")
            .column(Column::new(col, ty.clone()))
            .check(Check::new("t_ck", old))]);
        let b = model([id_table("t")
            .column(Column::new(to, ty).renamed_from(col))
            .check(Check::new("t_ck", new))]);
        ok(&a, &b)
    };
    let cs = special(
        "lower",
        "name",
        "lower(lower) <> ''",
        "lower(name) <> ''",
        SqlType::Text,
    );
    assert_eq!(kinds(&cs), ["RenameColumn"], "{}", render(&cs));
    let cs = special(
        "text",
        "body",
        "text::text <> ''",
        "body::text <> ''",
        SqlType::Text,
    );
    assert_eq!(kinds(&cs), ["RenameColumn"], "{}", render(&cs));
    let cs = special(
        "date",
        "day",
        "date > date '2020-02-29'",
        "day > date '2020-02-29'",
        SqlType::Date,
    );
    assert_eq!(kinds(&cs), ["RenameColumn"], "{}", render(&cs));
    // indexes and generated columns too
    let a = model([id_table("t")
        .column(Column::new("a", SqlType::Text))
        .column(int("n"))
        .column(int("g").generated_always_as("n * 2"))
        .index(
            Index::new("t_i", [IndexColumn::expression("lower(a)")]).where_clause("a IS NOT NULL"),
        )]);
    let b = model([id_table("t")
        .column(Column::new("b", SqlType::Text).renamed_from("a"))
        .column(int("m").renamed_from("n"))
        .column(int("g").generated_always_as("m * 2"))
        .index(
            Index::new("t_i", [IndexColumn::expression("lower(b)")]).where_clause("b IS NOT NULL"),
        )]);
    let cs = ok(&a, &b);
    assert_eq!(
        kinds(&cs),
        ["RenameColumn", "RenameColumn"],
        "{}",
        render(&cs)
    );
}

#[test]
fn expressions_that_change_meaning_are_rebuilt() {
    // `"A"` is another column: the check moves from `A` to `b`
    let cs = rename_case(Some("A"), "\"A\" > 0", "\"b\" > 0");
    assert!(
        has(&cs, "AddCheck"),
        "the check now reads b, not A:\n{}",
        render(&cs)
    );
    // a literal that spells the old name is data
    let cs = rename_case(None, "a <> 'a'", "b <> 'b'");
    assert!(
        has(&cs, "AddCheck"),
        "the literal changed:\n{}",
        render(&cs)
    );
    // the check reads another column now
    let cs = rename_case(Some("c"), "a > 0", "c > 0");
    assert!(has(&cs, "AddCheck"), "{}", render(&cs));
    // qualified names are left alone (documented): rebuilt, which is correct
    let cs = rename_case(None, "t.a > 0", "t.b > 0");
    assert!(
        has(&cs, "AddCheck") && has(&cs, "RenameColumn"),
        "{}",
        render(&cs)
    );
}

#[test]
fn renames_are_applied_before_the_rest_of_the_diff() {
    // rename + retype + new default of the same column: one rename, then the alterations on the new name
    let a = model([id_table("t")
        .column(int("a").default_literal(1_i64))
        .check(Check::new("t_ck", "a > 0"))]);
    let b = model([id_table("t")
        .column(
            Column::new("b", SqlType::BigInt)
                .renamed_from("a")
                .default_literal(2_i64),
        )
        .check(Check::new("t_ck", "b > 0"))]);
    let cs = ok(&a, &b);
    assert_eq!(
        kinds(&cs),
        [
            "RenameColumn",
            "DropDefault",
            "AlterColumnType",
            "SetDefault"
        ],
        "{}",
        render(&cs)
    );
    assert!(
        cs.iter()
            .skip(1)
            .all(|c| !format!("{c:?}").contains("\"a\"")),
        "{cs:?}"
    );
    // FK to a renamed table's renamed column: nothing but renames
    let old = model([
        id_table("org")
            .column(int("code").not_null())
            .unique(Unique::new(["code"]).named("org_code_uq")),
        id_table("member")
            .column(int("org_code"))
            .foreign_key(ForeignKey::new(["org_code"], public("org"), ["code"]).named("m_fk")),
    ]);
    let mut company = Table::new(public("company"))
        .column(int("id").not_null())
        .primary_key(PrimaryKey::new(["id"]).named("org_pkey"))
        .column(int("ref").not_null().renamed_from("code"))
        .unique(Unique::new(["ref"]).named("org_code_uq"));
    company.renamed_from = Some("org".into());
    let new = model([
        company,
        id_table("member")
            .column(int("org_code"))
            .foreign_key(ForeignKey::new(["org_code"], public("company"), ["ref"]).named("m_fk")),
    ]);
    let cs = ok(&old, &new);
    assert_eq!(
        kinds(&cs),
        ["RenameTable", "RenameColumn"],
        "{}",
        render(&cs)
    );
}

// ---- EnumValueUsed -----------------------------------------------------------------------------------------------

fn evu(r: Result<Vec<Change>, GenerateError>, what: &str) {
    match r {
        Err(GenerateError::EnumValueUsed {
            name,
            value,
            used_by,
        }) => {
            assert_eq!(name, mood(), "{what}");
            assert_eq!(value, "c", "{what}");
            assert!(!used_by.is_empty(), "{what}");
        }
        other => panic!(
            "{what}: expected EnumValueUsed, got {:?}",
            other.map(|c| render(&c))
        ),
    }
}

#[test]
fn enum_value_used_is_detected() {
    let e = |labels: &[&str]| Model::new().with_enum(Enum::new(mood(), labels.iter().copied()));
    let ab: &[&str] = &["a", "b"];
    let abc: &[&str] = &["a", "b", "c"];
    let base =
        |labels: &[&str]| e(labels).with_table(id_table("t").column(Column::new("m", ty_mood())));
    let with_t = |labels: &[&str], f: &dyn Fn(Table) -> Table| {
        e(labels).with_table(f(id_table("t").column(Column::new("m", ty_mood()))))
    };
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| {
                t.column(Column::new("n", ty_mood()).default_literal("c"))
            }),
        ),
        "add column default",
    );
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| {
                t.column(Column::new("n", ty_mood()).default_sql("'c'::public.mood"))
            }),
        ),
        "add column sql default",
    );
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| {
                let mut t = t;
                t.columns[1].default = Some(diesel_kit::model::DefaultValue::Literal("c".into()));
                t
            }),
        ),
        "set default literal",
    );
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| t.check(Check::new("t_ck", "m <> 'c'"))),
        ),
        "add check",
    );
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| {
                t.index(Index::new("t_i", [IndexColumn::column("m")]).where_clause("m = 'c'"))
            }),
        ),
        "index predicate",
    );
    evu(
        d(
            &base(ab),
            &with_t(abc, &|t| {
                t.index(Index::new("t_i", [IndexColumn::expression("(m = 'c')")]))
            }),
        ),
        "index expression",
    );
    evu(
        d(
            &e(ab),
            &e(abc)
                .with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal("c"))),
        ),
        "create table default",
    );
    evu(
        d(
            &e(ab),
            &e(abc).with_table(
                id_table("t")
                    .column(Column::new("m", ty_mood()))
                    .check(Check::new("t_ck", "m <> 'c'")),
            ),
        ),
        "create table check",
    );
    evu(
        d(
            &base(ab),
            &base(abc).with_object(
                SqlObject::new(
                    public("v"),
                    SqlObjectKind::View,
                    "CREATE VIEW v AS SELECT 'c'::public.mood",
                )
                .drop_sql("DROP VIEW v")
                .depends_on([mood()]),
            ),
        ),
        "raw object",
    );
    // a changed check is a new item too
    let ck = |labels: &[&str], expr: &str| {
        e(labels).with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()))
                .check(Check::new("t_ck", expr)),
        )
    };
    evu(
        d(&ck(ab, "m <> 'a'"), &ck(abc, "m <> 'c'")),
        "changed check",
    );
    // a label that needs escaping
    let base_q = Model::new()
        .with_enum(Enum::new(mood(), ["a"]))
        .with_table(id_table("t").column(Column::new("m", ty_mood())));
    let used = Model::new()
        .with_enum(Enum::new(mood(), ["a", "it's"]))
        .with_table(id_table("t").column(Column::new("m", ty_mood())))
        .with_table(id_table("u").column(Column::new("m", ty_mood()).default_literal("it's")));
    let r = d(&base_q, &used);
    assert!(
        matches!(r, Err(GenerateError::EnumValueUsed { ref value, .. }) if value == "it's"),
        "{r:?}"
    );
}

#[test]
fn enum_value_used_false_positives_only_in_the_safe_direction() {
    let e = |labels: &[&str]| Model::new().with_enum(Enum::new(mood(), labels.iter().copied()));
    let t = |labels: &[&str], check: &str| {
        e(labels).with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()))
                .column(Column::new("note", SqlType::Text))
                .check(Check::new("t_ck", check)),
        )
    };
    // an existing, unchanged item that happens to contain the label: nothing new uses it
    assert!(
        d(
            &t(&["a", "b"], "note <> 'c'"),
            &t(&["a", "b", "c"], "note <> 'c'")
        )
        .is_ok()
    );
    // a new default that uses an old label
    let def = |labels: &[&str], dv: &str| {
        e(labels).with_table(id_table("t").column(Column::new("m", ty_mood()).default_literal(dv)))
    };
    assert!(d(&def(&["a", "b"], "a"), &def(&["a", "b", "c"], "b")).is_ok());
    // recreating the enum (not ADD VALUE) may use the new label at once
    assert!(d(&def(&["a", "b"], "a"), &def(&["b", "a", "c"], "c")).is_ok());
    // the documented textual over-approximation: a text check in a table with a column of the enum
    assert!(matches!(
        d(
            &t(&["a", "b"], "note <> 'x'"),
            &t(&["a", "b", "c"], "note <> 'c'")
        ),
        Err(GenerateError::EnumValueUsed { .. })
    ));
    // two migrations: the enum first, then the use
    let first = generate::plan(None, &def(&["a", "b"], "a"), None)
        .unwrap()
        .unwrap();
    let second = generate::plan(Some(&first.snapshot), &def(&["a", "b", "c"], "a"), None)
        .unwrap()
        .unwrap();
    assert!(
        generate::plan(Some(&second.snapshot), &def(&["a", "b", "c"], "c"), None)
            .unwrap()
            .is_some()
    );
}

// ---- files -------------------------------------------------------------------------------------------------------

#[test]
fn files_numbering_layout_and_chain() {
    let dir = temp_dir("layout");
    let m1 = model([id_table("a")]);
    let m2 = model([id_table("a"), id_table("b")]);
    let m3 = model([id_table("b")]);
    let f1 = generate::generate(&dir, "Initial schema", &m1, None)
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(f1, dir.join("0001_initial_schema"));
    assert!(f1.join("migration.sql").is_file() && f1.join("snapshot.json").is_file());
    // nothing changed: no folder, and running it again changes nothing
    assert_eq!(generate::generate(&dir, "again", &m1, None).unwrap(), None);
    assert_eq!(generate::generate(&dir, "again", &m1, None).unwrap(), None);
    assert_eq!(folders(&dir), ["0001_initial_schema"]);
    let f2 = generate::generate(&dir, "add b", &m2, None)
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(f2.file_name().unwrap(), "0002_add_b");
    let s1 = Snapshot::read(f1.join("snapshot.json")).unwrap();
    let s2 = Snapshot::read(f2.join("snapshot.json")).unwrap();
    assert_eq!(s2.prev_id.as_deref(), Some(s1.id.as_str()));
    // a hand-written folder without snapshot and a gap: the number counts, the snapshot chain skips it
    std::fs::create_dir_all(dir.join("0007_hand_written")).unwrap();
    std::fs::write(dir.join("0007_hand_written/migration.sql"), "SELECT 1;").unwrap();
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(dir.join("0099_a_file_not_a_folder"), "x").unwrap();
    let latest = generate::latest_snapshot(&dir).unwrap().unwrap();
    assert_eq!(latest.folder, "0002_add_b");
    let f3 = generate::generate(&dir, "drop a", &m3, None)
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(f3.file_name().unwrap(), "0008_drop_a");
    let s3 = Snapshot::read(f3.join("snapshot.json")).unwrap();
    assert_eq!(s3.prev_id.as_deref(), Some(s2.id.as_str()));
    assert!(
        std::fs::read_to_string(f3.join("migration.sql"))
            .unwrap()
            .contains("DROP TABLE \"public\".\"a\"")
    );
    // past 9999 the number just grows
    std::fs::create_dir_all(dir.join("9999_big")).unwrap();
    let f4 = generate::generate(
        &dir,
        "next",
        &model([id_table("c")]),
        Some(&mut AlwaysCreate),
    )
    .unwrap()
    .unwrap()
    .path;
    assert_eq!(f4.file_name().unwrap(), "10000_next");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drop_restores_the_previous_snapshot_and_its_number() {
    use diesel_kit::migrate::{MigrateError, drop_migration};
    let dir = temp_dir("drop");
    let m1 = model([id_table("a")]);
    let m2 = model([id_table("a"), id_table("b")]);
    generate::generate(&dir, "one", &m1, None).unwrap().unwrap();
    generate::generate(&dir, "two", &m2, None).unwrap().unwrap();
    // only the newest one, and only an existing folder (no path tricks)
    assert!(matches!(
        drop_migration(&dir, "0001_one", None),
        Err(MigrateError::NotLatest { latest, .. }) if latest == "0002_two"
    ));
    for bad in ["0003_three", "../0002_two", "0002_two/", ""] {
        let r = drop_migration(&dir, bad, None);
        assert!(
            matches!(r, Err(MigrateError::NotFound { .. })),
            "{bad}: {r:?}"
        );
    }
    assert_eq!(folders(&dir), ["0001_one", "0002_two"]);
    drop_migration(&dir, "0002_two", None).unwrap();
    assert_eq!(folders(&dir), ["0001_one"]);
    assert_eq!(
        generate::latest_snapshot(&dir).unwrap().unwrap().folder,
        "0001_one"
    );
    // the next generate plans from 0001 again and takes the freed number
    let f = generate::generate(&dir, "two again", &m2, None)
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(f.file_name().unwrap(), "0002_two_again");
    // a hand-written newest migration without a snapshot can be dropped too
    std::fs::create_dir_all(dir.join("0003_hand")).unwrap();
    std::fs::write(dir.join("0003_hand/migration.sql"), "SELECT 1;").unwrap();
    drop_migration(&dir, "0003_hand", None).unwrap();
    assert_eq!(
        generate::latest_snapshot(&dir).unwrap().unwrap().folder,
        "0002_two_again"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn files_never_overwrite() {
    let dir = temp_dir("overwrite");
    let m1 = model([id_table("a")]);
    generate::generate(&dir, "one", &m1, None).unwrap().unwrap();
    // a plain file holding the next folder's name (ignored when numbering): the folder cannot be made and the file
    // is left alone
    std::fs::write(dir.join("0002_two"), "precious").unwrap();
    let r = generate::generate(&dir, "two", &model([id_table("a"), id_table("b")]), None);
    assert!(matches!(r, Err(GenerateError::Io(_))), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("0002_two")).unwrap(),
        "precious"
    );
    // write_migration next to an existing folder takes the next number
    let mig = generate::plan(None, &m1, None).unwrap().unwrap();
    std::fs::remove_file(dir.join("0002_two")).unwrap();
    std::fs::create_dir_all(dir.join("0002_two")).unwrap();
    std::fs::write(dir.join("0002_two/migration.sql"), "precious").unwrap();
    let f = generate::write_migration(&dir, "two", &mig).unwrap();
    assert_eq!(f.file_name().unwrap(), "0003_two");
    assert_eq!(
        std::fs::read_to_string(dir.join("0002_two/migration.sql")).unwrap(),
        "precious"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slugs() {
    let dir = temp_dir("slugs");
    let mig = generate::plan(None, &model([id_table("a")]), None)
        .unwrap()
        .unwrap();
    let long = "x".repeat(100);
    let cut = format!("{}!!zzz", "a".repeat(59));
    let x60 = "x".repeat(60);
    let a59 = "a".repeat(59);
    for (name, want) in [
        ("Add Invoices!", "add_invoices"),
        ("  Añadir facturación  ", "a_adir_facturaci_n"),
        ("../x", "x"),
        ("..\\..\\etc/passwd", "etc_passwd"),
        ("/abs/path", "abs_path"),
        ("a\0b", "a_b"),
        ("CamelCase", "camelcase"),
        ("0001", "0001"),
        ("e\u{301}t\u{202e}e", "e_t_e"),
        (long.as_str(), x60.as_str()),
        (cut.as_str(), a59.as_str()),
    ] {
        let f = generate::write_migration(&dir, name, &mig).unwrap();
        let folder = f.file_name().unwrap().to_string_lossy().into_owned();
        let slug = folder.split_once('_').unwrap().1;
        assert_eq!(slug, want, "{name:?}");
        assert_eq!(f.parent().unwrap(), dir, "{name:?} escaped the folder");
    }
    for bad in ["", "   ", "___", "🦀", "ÑÑ", "../", "\u{202e}"] {
        assert!(
            matches!(
                generate::write_migration(&dir, bad, &mig),
                Err(GenerateError::BadName(_))
            ),
            "{bad:?}"
        );
        // checked before anything is read or written
        let fresh = temp_dir("slugs-bad");
        assert!(matches!(
            generate::generate(&fresh, bad, &model([id_table("a")]), None),
            Err(GenerateError::BadName(_))
        ));
        assert!(!fresh.exists(), "{bad:?} created the folder");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn files_are_deterministic() {
    let m = Model::new()
        .with_schema("app")
        .with_enum(Enum::new(mood(), ["a", "it's", "✓"]))
        .with_sequence(Sequence::new(public("s")).start(3))
        .with_table(
            id_table("t")
                .column(Column::new("m", ty_mood()).default_literal("✓"))
                .check(Check::new("t_ck", "m <> 'a'")),
        )
        .with_object(
            SqlObject::new(
                public("f"),
                SqlObjectKind::Function,
                "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
            )
            .drop_sql("DROP FUNCTION f()"),
        );
    let read = |p: &Path| {
        (
            std::fs::read(p.join("migration.sql")).unwrap(),
            std::fs::read(p.join("snapshot.json")).unwrap(),
        )
    };
    let a = temp_dir("det-a");
    let b = temp_dir("det-b");
    let fa = generate::generate(&a, "x", &m, None).unwrap().unwrap().path;
    let fb = generate::generate(&b, "x", &m, None).unwrap().unwrap().path;
    assert_eq!(read(&fa), read(&fb));
    let m2 = m.clone().with_table(id_table("u"));
    let fa = generate::generate(&a, "y", &m2, None)
        .unwrap()
        .unwrap()
        .path;
    let fb = generate::generate(&b, "y", &m2, None)
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(read(&fa), read(&fb));
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn a_corrupt_latest_snapshot_is_an_error_not_a_panic() {
    let dir = temp_dir("corrupt");
    generate::generate(&dir, "one", &model([id_table("a")]), None)
        .unwrap()
        .unwrap();
    let deep = "[".repeat(100_000);
    for junk in ["", "{", "null", "[]", "{\"__proto__\": {}}", deep.as_str()] {
        std::fs::write(dir.join("0001_one/snapshot.json"), junk).unwrap();
        let r = std::panic::catch_unwind(|| {
            generate::generate(&dir, "two", &model([id_table("b")]), None)
        });
        assert!(
            matches!(r, Ok(Err(GenerateError::Snapshot(_)))),
            "{:?}: {r:?}",
            junk.chars().take(20).collect::<String>()
        );
    }
    assert_eq!(folders(&dir), ["0001_one"]);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- random evolution, offline -----------------------------------------------------------------------------------

/// Hundreds of seeded evolutions: planning is deterministic, and planning the target again from the chained snapshot
/// is `None` (the PostgreSQL side is `generate_pg::pg_random_evolution`).
#[test]
fn random_evolution_converges() {
    let mut ran = 0;
    let mut problems = Vec::new();
    for i in 0..300_u64 {
        let mut g = Gen::new(0xC0DE ^ i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut models = vec![g.model()];
        let mut rs = vec![None];
        for _ in 0..3 {
            let mut next = models.last().unwrap().clone();
            clear_hints(&mut next);
            let (_, script) = g.mutate(&mut next);
            models.push(next);
            rs.push(Some(scripted(script)));
        }
        if models.iter().any(|m| m.validate().is_err()) {
            continue;
        }
        ran += 1;
        let first = plan_chain(&models, &mut rs.clone());
        let again = plan_chain(&models, &mut rs.clone());
        match (&first, &again) {
            (Ok((a, sa)), Ok((b, sb))) => {
                if a != b || sa != sb {
                    problems.push(format!("#{i}: not deterministic"));
                }
                if let Some(last) = sa.last()
                    && let Ok(Some(m)) = generate::plan(Some(last), models.last().unwrap(), None)
                {
                    problems.push(format!(
                        "#{i}: planning the same schema again gives\n{}",
                        m.sql
                    ));
                }
            }
            (Err((_, GenerateError::EnumValueUsed { .. })), _) => {}
            (Err((k, e)), _) => problems.push(format!("#{i}: step {k}: {e}")),
            _ => problems.push(format!("#{i}: not deterministic")),
        }
    }
    assert!(ran > 150, "only {ran} valid evolutions");
    let cascades = generate_support::take_cascades();
    assert!(cascades.is_empty(), "CASCADE emitted: {cascades:?}");
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// ---- hostile input -----------------------------------------------------------------------------------------------

fn garbage_name(rng: &mut Rng) -> String {
    let pool = [
        "",
        " ",
        "id",
        "a",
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
        "'",
        "\"",
        "--",
        "/*",
        "$$",
    ];
    let mut s = (*rng.pick(&pool)).to_owned();
    if rng.below(3) == 0 {
        s.push_str(rng.pick(&pool));
    }
    if rng.below(10) == 0 {
        s = s.repeat(40);
    }
    s
}

/// Like `adversarial.rs`'s garbage generator, plus hostile SQL text, hints and sequence options.
fn garbage_model(rng: &mut Rng) -> Model {
    let mut m = Model::new();
    for _ in 0..rng.below(3) {
        m = m.with_schema(garbage_name(rng));
    }
    for _ in 0..rng.below(3) {
        let labels: Vec<String> = (0..rng.below(4)).map(|_| garbage_name(rng)).collect();
        let mut e = Enum::new(public(&garbage_name(rng)), labels);
        if rng.below(3) == 0 {
            e = e.renamed_from(garbage_name(rng));
        }
        m = m.with_enum(e);
    }
    for _ in 0..rng.below(3) {
        let mut s = Sequence::new(public(&garbage_name(rng)));
        if rng.below(2) == 0 {
            s = s
                .increment([0, -1, i64::MIN, i64::MAX][rng.below(4)])
                .min_value(i64::MAX)
                .max_value(i64::MIN);
        }
        m = m.with_sequence(s);
    }
    let tables: Vec<String> = (0..rng.below(5)).map(|_| garbage_name(rng)).collect();
    for name in &tables {
        let mut t = Table::new(ObjectName::new(garbage_name(rng), name.clone()));
        if rng.below(3) == 0 {
            t.renamed_from = Some(garbage_name(rng));
        }
        for _ in 0..rng.below(5) {
            let ty = match rng.below(6) {
                0 => SqlType::Enum(public(&garbage_name(rng))),
                1 => SqlType::Custom(garbage_name(rng)),
                2 => SqlType::Integer.array().array(),
                3 => SqlType::Varchar(Some(u32::MAX)),
                _ => SqlType::Text,
            };
            let mut col = Column::new(garbage_name(rng), ty);
            match rng.below(5) {
                0 => col = col.default_sql(garbage_name(rng)),
                1 => col = col.generated_always_as(garbage_name(rng)),
                2 => col = col.identity(IdentityKind::Always),
                3 => col = col.renamed_from(garbage_name(rng)),
                _ => {}
            }
            t = t.column(col);
        }
        let some =
            |r: &mut Rng| -> Vec<String> { (0..r.below(3)).map(|_| garbage_name(r)).collect() };
        if rng.below(2) == 0 {
            t = t.primary_key(PrimaryKey::new(some(rng)));
        }
        if rng.below(2) == 0 {
            t = t.unique(Unique::new(some(rng)));
        }
        if rng.below(2) == 0 {
            t = t.check(Check::new(garbage_name(rng), garbage_name(rng)));
        }
        if rng.below(2) == 0 {
            let target = public(rng.pick(&tables));
            t = t.foreign_key(ForeignKey::new(some(rng), target, some(rng)));
        }
        if rng.below(2) == 0 {
            let cols: Vec<IndexColumn> = some(rng).into_iter().map(IndexColumn::column).collect();
            t = t.index(Index::new(garbage_name(rng), cols).where_clause(garbage_name(rng)));
        }
        m = m.with_table(t);
    }
    for _ in 0..rng.below(4) {
        let deps: Vec<ObjectName> = (0..rng.below(3))
            .map(|_| public(&garbage_name(rng)))
            .collect();
        let mut o = SqlObject::new(
            public(&garbage_name(rng)),
            SqlObjectKind::Other,
            garbage_name(rng),
        )
        .depends_on(deps);
        if rng.below(2) == 0 {
            o = o.drop_sql(garbage_name(rng));
        }
        m = m.with_object(o);
    }
    m
}

struct Hostile(Rng);

impl RenameResolver for Hostile {
    fn resolve(&mut self, r: &generate::RenameRequest<'_>) -> generate::RenameAnswer {
        match self.0.below(3) {
            0 => generate::RenameAnswer::Create,
            1 => generate::RenameAnswer::RenameFrom(self.0.below(r.candidates.len() + 2)),
            _ => generate::RenameAnswer::RenameFrom(usize::MAX),
        }
    }
}

#[test]
fn hostile_models_never_panic() {
    let mut rng = Rng(0x0BAD_5EED);
    for i in 0..2_000_u64 {
        let a = garbage_model(&mut rng);
        let b = garbage_model(&mut rng);
        let r = std::panic::catch_unwind(|| {
            let x = diff(&a, &b, Some(&mut Hostile(Rng(i + 1))));
            let _ = diff(&a, &b, None);
            let _ = generate::plan(None, &b, None);
            if let Ok(cs) = &x {
                let _ = render(cs);
                generate_support::note_cascades(cs);
            }
            diff(&a, &a, None)
        });
        match r {
            Ok(Ok(cs)) => assert!(
                cs.is_empty() || a.validate().is_err(),
                "#{i}: a model against itself is not empty:\n{}",
                render(&cs)
            ),
            Ok(Err(_)) => {}
            Err(_) => panic!("#{i} panicked:\nold {a:#?}\nnew {b:#?}"),
        }
    }
    let cascades = generate_support::take_cascades();
    assert!(cascades.is_empty(), "CASCADE emitted: {cascades:?}");
}

#[test]
fn deep_and_wide_models_are_fast() {
    // 300 tables in a foreign-key chain and 300 raw objects in a depends_on chain, created and dropped at once
    let mut m = Model::new();
    for i in 0..300 {
        let mut t = id_table(&format!("t{i}")).column(int("prev"));
        if i > 0 {
            t = t.foreign_key(ForeignKey::new(
                ["prev"],
                public(&format!("t{}", i - 1)),
                ["id"],
            ));
        }
        m = m.with_table(t);
        let deps = if i > 0 {
            vec![public(&format!("o{}", i - 1))]
        } else {
            vec![public("t0")]
        };
        m = m.with_object(
            SqlObject::new(
                public(&format!("o{i}")),
                SqlObjectKind::View,
                format!("CREATE o{i}"),
            )
            .drop_sql(format!("DROP o{i}"))
            .depends_on(deps),
        );
    }
    let start = std::time::Instant::now();
    let up = ok(&Model::new(), &m);
    let down = ok(&m, &Model::new());
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    assert_phase_order(&up);
    assert_phase_order(&down);
    let creates = object_names(&up, "create");
    assert_eq!(creates.first().map(String::as_str), Some("o0"));
    assert_eq!(creates.last().map(String::as_str), Some("o299"));
}
