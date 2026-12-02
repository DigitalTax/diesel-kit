//! Differential test against drizzle-kit (#14). A seeded random walk of schema changes: each step is one change to a
//! `Model`, written once for diesel-kit (the model) and once as the same Drizzle schema (`to_drizzle`). diesel-kit's
//! migration (`generate::plan`) and drizzle-kit's (`generateMigration`, run by `tests/drizzle/driver.mjs`) are applied
//! to two databases, and after every step their catalogs (`diesel_kit::catalog`) must be equal, column order and
//! identity sequence names aside (documented drift, `docs/check.md`). At the end every kind of `generate::Change` must
//! have come up at least once.
//!
//! The walk avoids what drizzle-kit 0.31 gets wrong (each spot says why), so a failure points at diesel-kit: renaming
//! a table with an identity column (drizzle-kit crashes), moving a table with row level security to another schema,
//! dropping a table other tables reference, adding an identity to a nullable column, turning `CYCLE` off, a unique
//! constraint repeating the primary key in `CREATE TABLE`, and type changes with no assignment cast (drizzle-kit never
//! writes `USING`; diesel-kit's `USING` is still exercised by enum recreation). Columns used by keys, checks, generated
//! columns or foreign keys are not dropped, retyped or renamed in ways that need dependent objects rebuilt.
//!
//! Runs only with `DIESEL_KIT_PG_CONTAINER=<running postgres container publishing 5432, trust auth for postgres>` and
//! `npm ci` done in `tests/drizzle` (pinned drizzle-kit and drizzle-orm). `DIESEL_KIT_DRIZZLE_SEED` and
//! `DIESEL_KIT_DRIZZLE_STEPS` replay another walk; CI uses the defaults. The SQL of every step is kept under
//! `target/tmp/drizzle_differential/` for debugging.
//!
//! Written against the public contract only (`docs/`, the public API), not `generate`'s source.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::unnecessary_wraps,
    reason = "tests"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use diesel_kit::Model;
use diesel_kit::catalog;
use diesel_kit::generate::{self, RenameAnswer, RenameRequest, RenameResolver};
use diesel_kit::model::{
    Check, Column, DefaultValue, Enum, ForeignKey, IdentityKind, Index, IndexColumn, IndexKey,
    Literal, ObjectName, PrimaryKey, ReferentialAction, Sequence, SortOrder, SqlObject,
    SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::snapshot::Snapshot;
use postgres::{Client, Config, NoTls};

const DEFAULT_SEED: u64 = 14;
const DEFAULT_STEPS: usize = 600;

/// Every `Change` kind; the walk must produce each one (none needs skipping: drizzle-kit can express them all).
const KINDS: &[&str] = &[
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

/// `SplitMix64`: small, seedable, the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }
}

/// A rename the step makes: `from`/`to` as diesel-kit's resolver sees them, `drizzle` as the driver answers
/// drizzle-kit's prompt (`schema.old>schema.new`, or `table.old>new` for columns).
struct Rename {
    from: String,
    to: String,
    drizzle: String,
}

struct Step {
    what: String,
    renames: Vec<Rename>,
}

fn step(what: impl Into<String>) -> Option<Step> {
    Some(Step {
        what: what.into(),
        renames: Vec::new(),
    })
}

/// Answers diesel-kit's rename questions from the step's renames (everything else is created).
struct Answers<'a>(&'a [Rename]);

impl RenameResolver for Answers<'_> {
    fn resolve(&mut self, request: &RenameRequest<'_>) -> RenameAnswer {
        self.0
            .iter()
            .filter(|r| r.to == request.created)
            .find_map(|r| request.candidates.iter().position(|c| *c == r.from))
            .map_or(RenameAnswer::Create, RenameAnswer::RenameFrom)
    }
}

fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

fn qualified(name: &ObjectName) -> String {
    format!("{}.{}", quoted(&name.schema), quoted(&name.name))
}

/// Whether anything in the table refers to column `c` (keys, indexes, checks, foreign keys, generated columns).
fn column_used(t: &Table, c: &str) -> bool {
    let q = quoted(c);
    t.primary_key
        .as_ref()
        .is_some_and(|k| k.columns.iter().any(|x| x == c))
        || t.uniques.iter().any(|u| u.columns.iter().any(|x| x == c))
        || t.indexes.iter().any(|i| {
            i.columns
                .iter()
                .any(|x| x.key == IndexKey::Column(c.to_owned()))
                || i.where_clause.as_ref().is_some_and(|w| w.contains(&q))
        })
        || t.checks.iter().any(|k| k.expression.contains(&q))
        || t.foreign_keys
            .iter()
            .any(|f| f.columns.iter().any(|x| x == c))
        || t.columns
            .iter()
            .any(|x| x.generated.as_ref().is_some_and(|g| g.contains(&q)))
}

/// Whether a foreign key of any table points at `table.column`.
fn referenced(m: &Model, table: &ObjectName, c: &str) -> bool {
    m.tables
        .iter()
        .flat_map(|t| &t.foreign_keys)
        .any(|f| f.references == *table && f.referenced_columns.iter().any(|x| x == c))
}

fn is_int(ty: &SqlType) -> bool {
    matches!(ty, SqlType::SmallInt | SqlType::Integer | SqlType::BigInt)
}

/// A plain column: no identity, not generated.
fn plain(c: &Column) -> bool {
    c.identity.is_none() && c.generated.is_none()
}

/// Type changes that PostgreSQL does with an assignment cast (drizzle-kit never writes `USING`).
const RETYPES: &[(SqlType, SqlType)] = &[
    (SqlType::SmallInt, SqlType::Integer),
    (SqlType::Integer, SqlType::BigInt),
    (SqlType::Integer, SqlType::Text),
    (SqlType::Text, SqlType::Varchar(Some(40))),
    (SqlType::Varchar(Some(20)), SqlType::Text),
    (SqlType::Varchar(Some(20)), SqlType::Varchar(Some(40))),
    (SqlType::Varchar(Some(40)), SqlType::Varchar(Some(20))),
    (SqlType::BigInt, SqlType::Integer),
];

struct Walk {
    rng: Rng,
    counter: usize,
}

impl Walk {
    fn name(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}", self.counter)
    }

    fn schema(&mut self, m: &Model) -> String {
        match self.rng.pick(&m.schemas) {
            Some(s) if self.rng.chance(40) => s.clone(),
            _ => ObjectName::PUBLIC.to_owned(),
        }
    }

    fn table(&mut self, m: &Model) -> Option<usize> {
        (!m.tables.is_empty()).then(|| self.rng.below(m.tables.len()))
    }

    /// A random column of table `t` matching `keep`.
    fn column(&mut self, t: &Table, keep: impl Fn(&Column) -> bool) -> Option<String> {
        let names: Vec<_> = t
            .columns
            .iter()
            .filter(|c| keep(c))
            .map(|c| c.name.clone())
            .collect();
        self.rng.pick(&names).cloned()
    }

    fn column_type(&mut self, m: &Model) -> SqlType {
        let enums: Vec<_> = m
            .enums
            .iter()
            .map(|e| SqlType::Enum(e.name.clone()))
            .collect();
        if self.rng.chance(20)
            && let Some(e) = self.rng.pick(&enums)
        {
            return e.clone();
        }
        let types = [
            SqlType::Integer,
            SqlType::BigInt,
            SqlType::SmallInt,
            SqlType::Text,
            SqlType::Varchar(Some(20)),
            SqlType::Boolean,
            SqlType::Timestamp {
                precision: Some(3),
                with_time_zone: true,
            },
            SqlType::Jsonb,
            SqlType::Uuid,
            SqlType::Text.array(),
        ];
        self.rng.pick(&types).unwrap().clone()
    }

    fn default_for(&mut self, m: &Model, ty: &SqlType) -> DefaultValue {
        let n = i64::try_from(self.rng.below(100)).unwrap();
        match ty {
            t if is_int(t) => DefaultValue::Literal(Literal::Int(n)),
            SqlType::Text | SqlType::Varchar(_) => {
                DefaultValue::Literal(Literal::Text(format!("v{n}")))
            }
            SqlType::Boolean => DefaultValue::Literal(Literal::Bool(n % 2 == 0)),
            SqlType::Timestamp { .. } => DefaultValue::Sql("now()".into()),
            SqlType::Jsonb => DefaultValue::Sql("'{}'::jsonb".into()),
            SqlType::Uuid => DefaultValue::Sql("gen_random_uuid()".into()),
            SqlType::Array(_) => DefaultValue::Sql("'{}'::text[]".into()),
            SqlType::Enum(e) => {
                let labels = &m.find_enum(e).unwrap().values;
                DefaultValue::Literal(Literal::Text(self.rng.pick(labels).unwrap().clone()))
            }
            other => panic!("no default for {other}"),
        }
    }

    /// A new column for table `t`: maybe identity, generated, not null, with a default.
    fn new_column(&mut self, m: &Model, t: &Table) -> Column {
        let name = self.name("c");
        let ty = self.column_type(m);
        if is_int(&ty) && self.rng.chance(20) {
            let kind = if self.rng.chance(50) {
                IdentityKind::Always
            } else {
                IdentityKind::ByDefault
            };
            return Column::new(name, ty).identity(kind);
        }
        if let Some(base) = self.column(t, |c| c.ty == SqlType::Integer && c.generated.is_none())
            && self.rng.chance(25)
        {
            return Column::new(name, SqlType::Integer)
                .generated_always_as(format!("({} * 2)", quoted(&base)));
        }
        let mut c = Column::new(name, ty.clone());
        c.not_null = self.rng.chance(30);
        if self.rng.chance(50) {
            c.default = Some(self.default_for(m, &ty));
        }
        c
    }

    fn check_for(c: &Column) -> String {
        let q = quoted(&c.name);
        match c.ty {
            ref t if is_int(t) => format!("{q} > 0"),
            SqlType::Text | SqlType::Varchar(_) => format!("{q} <> ''"),
            _ => format!("{q} IS NOT NULL"),
        }
    }

    /// One random change to `m`, or `None` when the chosen kind does not apply to the current model.
    fn mutate(&mut self, m: &mut Model) -> Option<Step> {
        match self.rng.below(34) {
            0 => {
                let s = self.name("s");
                m.schemas.push(s.clone());
                step(format!("create schema {s}"))
            }
            1 => {
                let s = self.rng.pick(&m.schemas)?.clone();
                let used = m
                    .tables
                    .iter()
                    .map(|t| &t.name)
                    .chain(m.enums.iter().map(|e| &e.name))
                    .chain(m.sequences.iter().map(|q| &q.name))
                    .chain(m.objects.iter().map(|o| &o.name))
                    .any(|n| n.schema == s);
                if used {
                    return None;
                }
                m.schemas.retain(|x| *x != s);
                step(format!("drop schema {s}"))
            }
            2 => {
                let name = ObjectName::new(self.schema(m), self.name("e"));
                let labels: Vec<_> = (0..2 + self.rng.below(3)).map(|_| self.name("l")).collect();
                m.enums.push(Enum::new(name.clone(), labels));
                step(format!("create enum {name}"))
            }
            3 => {
                let e = self.rng.pick(&m.enums)?.name.clone();
                let used = m
                    .tables
                    .iter()
                    .flat_map(|t| &t.columns)
                    .any(|c| c.ty == SqlType::Enum(e.clone()));
                if used {
                    return None;
                }
                m.enums.retain(|x| x.name != e);
                step(format!("drop enum {e}"))
            }
            4 => {
                let i = self.rng.below(m.enums.len().max(1));
                let label = self.name("l");
                let e = m.enums.get_mut(i)?;
                let at = self.rng.below(e.values.len() + 1);
                e.values.insert(at, label.clone());
                step(format!("add label {label} to {} at {at}", e.name))
            }
            5 => {
                // Remove a label no default uses, or swap two: the recreate path.
                let i = self.rng.below(m.enums.len().max(1));
                let defaults: BTreeSet<_> = m
                    .tables
                    .iter()
                    .flat_map(|t| &t.columns)
                    .filter_map(|c| match &c.default {
                        Some(DefaultValue::Literal(Literal::Text(v))) => Some(v.clone()),
                        _ => None,
                    })
                    .collect();
                let swap = self.rng.chance(50);
                let e = m.enums.get_mut(i)?;
                if e.values.len() < 2 {
                    return None;
                }
                let at = self.rng.below(e.values.len() - 1);
                if swap {
                    e.values.swap(at, at + 1);
                    step(format!("swap labels {at} and {} of {}", at + 1, e.name))
                } else if defaults.contains(&e.values[at]) {
                    None
                } else {
                    let label = e.values.remove(at);
                    step(format!("remove label {label} from {}", e.name))
                }
            }
            6 => {
                let old = self.rng.pick(&m.enums)?.name.clone();
                let new = self.moved(m, &old, "e");
                for c in m.tables.iter_mut().flat_map(|t| &mut t.columns) {
                    if c.ty == SqlType::Enum(old.clone()) {
                        c.ty = SqlType::Enum(new.clone());
                    }
                }
                let e = m.enums.iter_mut().find(|e| e.name == old).unwrap();
                e.name = new.clone();
                if old.schema == new.schema {
                    e.renamed_from = Some(old.name.clone());
                }
                Some(Self::renamed(&old, &new))
            }
            7 => {
                let mut q = Sequence::new(ObjectName::new(self.schema(m), self.name("q")));
                self.sequence_options(&mut q);
                let what = format!("create sequence {q:?}");
                m.sequences.push(q);
                step(what)
            }
            8 => {
                let i = self.rng.below(m.sequences.len().max(1));
                let mut q = m.sequences.get(i)?.clone();
                self.sequence_options(&mut q);
                let what = format!("alter sequence {q:?}");
                m.sequences[i] = q;
                step(what)
            }
            9 => {
                let old = self.rng.pick(&m.sequences)?.name.clone();
                let new = self.moved(m, &old, "q");
                m.sequences.iter_mut().find(|q| q.name == old).unwrap().name = new.clone();
                Some(Self::renamed(&old, &new))
            }
            10 => {
                let q = self.rng.pick(&m.sequences)?.name.clone();
                m.sequences.retain(|x| x.name != q);
                step(format!("drop sequence {q}"))
            }
            11 | 12 => {
                let name = ObjectName::new(self.schema(m), self.name("t"));
                let mut t =
                    Table::new(name.clone()).column(Column::new("id", SqlType::Integer).not_null());
                if self.rng.chance(70) {
                    let pk = if self.rng.chance(50) {
                        format!("{}_pkey", name.name)
                    } else {
                        self.name("pk")
                    };
                    t = t.primary_key(PrimaryKey::new(["id"]).named(pk));
                }
                for _ in 0..self.rng.below(4) {
                    let c = self.new_column(m, &t);
                    t = t.column(c);
                }
                if self.rng.chance(30) {
                    let c = t.columns[self.rng.below(t.columns.len())].clone();
                    t = t.check(Check::new(self.name("ck"), Self::check_for(&c)));
                }
                // Not on the key column: drizzle-kit's CREATE TABLE lets PostgreSQL drop a unique constraint
                // that repeats the primary key, diesel-kit keeps it (docs/generate.md, "Duplicate unique constraints").
                if self.rng.chance(30) && t.columns.len() > 1 {
                    let c = t.columns.last().unwrap().name.clone();
                    t = t.unique(Unique::new([c]).named(self.name("u")));
                }
                if self.rng.chance(20) {
                    t = t.row_level_security();
                }
                if self.rng.chance(30) {
                    // Named after the table, so a later table rename renames it too (RenameIndex).
                    let x = format!("{}_{}", name.name, self.name("i"));
                    t = t.index(Index::new(x, [IndexColumn::column("id")]));
                }
                m.tables.push(t);
                step(format!("create table {name}"))
            }
            13 => {
                let t = m.tables[self.table(m)?].name.clone();
                // drizzle-kit drops the table (CASCADE) before the foreign keys that point at it, then fails to drop
                // them: only drop tables nothing else references.
                let others = m
                    .tables
                    .iter()
                    .filter(|x| x.name != t)
                    .flat_map(|x| &x.foreign_keys);
                if others.into_iter().any(|f| f.references == t) {
                    return None;
                }
                m.tables.retain(|x| x.name != t);
                step(format!("drop table {t}"))
            }
            14 => {
                let i = self.table(m)?;
                if m.tables[i].columns.iter().any(|c| c.identity.is_some()) {
                    // drizzle-kit 0.31 crashes on a renamed table with an identity column: its sequence name changes.
                    return None;
                }
                let old = m.tables[i].name.clone();
                let new = self.moved(m, &old, "t");
                if new.schema != old.schema && m.tables[i].rls_enabled {
                    // drizzle-kit enables row level security on the new name before it moves the table there.
                    return None;
                }
                for f in m.tables.iter_mut().flat_map(|t| &mut t.foreign_keys) {
                    if f.references == old {
                        f.references = new.clone();
                    }
                }
                let t = &mut m.tables[i];
                t.name = new.clone();
                if old.schema == new.schema {
                    t.renamed_from = Some(old.name.clone());
                }
                // Names derived from the table follow it, as unnamed keys would: diesel-kit renames them.
                let (from, to) = (format!("{}_", old.name), format!("{}_", new.name));
                let follow = |n: &mut String| {
                    if let Some(rest) = n.strip_prefix(&from) {
                        *n = format!("{to}{rest}");
                    }
                };
                if let Some(k) = &mut t.primary_key {
                    follow(&mut k.name);
                }
                t.uniques.iter_mut().for_each(|u| follow(&mut u.name));
                t.indexes.iter_mut().for_each(|x| follow(&mut x.name));
                Some(Self::renamed(&old, &new))
            }
            15 => {
                let i = self.table(m)?;
                let t = &mut m.tables[i];
                t.rls_enabled = !t.rls_enabled;
                step(format!("rls {} on {}", t.rls_enabled, t.name))
            }
            16 | 17 => {
                let i = self.table(m)?;
                let c = self.new_column(m, &m.tables[i]);
                let what = format!("add column {c:?} to {}", m.tables[i].name);
                m.tables[i].columns.push(c);
                step(what)
            }
            18 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                let c = self.column(t, |c| {
                    !column_used(t, &c.name) && !referenced(m, &t.name, &c.name)
                })?;
                m.tables[i].columns.retain(|x| x.name != c);
                step(format!("drop column {c} of {}", m.tables[i].name))
            }
            19 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                let in_key = |c: &str| {
                    t.primary_key
                        .as_ref()
                        .is_some_and(|k| k.columns.iter().any(|x| x == c))
                        || t.foreign_keys
                            .iter()
                            .any(|f| f.columns.iter().any(|x| x == c))
                        || referenced(m, &t.name, c)
                };
                let old = self.column(t, |c| c.identity.is_none() && !in_key(&c.name))?;
                let new = self.name("c");
                let t = &mut m.tables[i];
                let (q_old, q_new) = (quoted(&old), quoted(&new));
                let rewrite = |s: &mut String| *s = s.replace(&q_old, &q_new);
                for c in &mut t.columns {
                    if c.name == old {
                        c.name.clone_from(&new);
                        c.renamed_from = Some(old.clone());
                    }
                    c.generated.iter_mut().for_each(rewrite);
                }
                t.checks.iter_mut().for_each(|k| rewrite(&mut k.expression));
                for u in &mut t.uniques {
                    u.columns
                        .iter_mut()
                        .filter(|x| **x == old)
                        .for_each(|x| x.clone_from(&new));
                }
                for x in &mut t.indexes {
                    x.where_clause.iter_mut().for_each(rewrite);
                    for k in &mut x.columns {
                        if k.key == IndexKey::Column(old.clone()) {
                            k.key = IndexKey::Column(new.clone());
                        }
                    }
                }
                Some(Step {
                    what: format!("rename column {old} to {new} in {}", t.name),
                    renames: vec![Rename {
                        from: old.clone(),
                        to: new.clone(),
                        drizzle: format!("{}.{old}>{new}", t.name.name),
                    }],
                })
            }
            20 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                let c = self.column(t, |c| {
                    c.generated.is_none()
                        && RETYPES.iter().any(|(from, _)| *from == c.ty)
                        && !t
                            .checks
                            .iter()
                            .any(|k| k.expression.contains(&quoted(&c.name)))
                        && !t.columns.iter().any(|x| {
                            x.generated
                                .as_ref()
                                .is_some_and(|g| g.contains(&quoted(&c.name)))
                        })
                        && !t.foreign_keys.iter().any(|f| f.columns.contains(&c.name))
                        && !referenced(m, &t.name, &c.name)
                })?;
                let from = t.find_column(&c).unwrap().ty.clone();
                let identity = t.find_column(&c).unwrap().identity.is_some();
                let options: Vec<_> = RETYPES
                    .iter()
                    .filter(|(f, to)| *f == from && (!identity || is_int(to)))
                    .map(|(_, to)| to.clone())
                    .collect();
                let to = self.rng.pick(&options)?.clone();
                let default = if self.rng.chance(50) && !identity {
                    Some(self.default_for(m, &to))
                } else {
                    None
                };
                let col = m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap();
                col.ty = to.clone();
                col.default = default;
                step(format!(
                    "retype {c} of {} from {from} to {to}",
                    m.tables[i].name
                ))
            }
            21 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                let in_pk = |c: &str| {
                    t.primary_key
                        .as_ref()
                        .is_some_and(|k| k.columns.iter().any(|x| x == c))
                };
                let c = self.column(t, |c| plain(c) && !in_pk(&c.name))?;
                let col = m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap();
                col.not_null = !col.not_null;
                step(format!("not null {} on {c}", col.not_null))
            }
            22 | 23 => {
                let i = self.table(m)?;
                let c = self.column(&m.tables[i], plain)?;
                let ty = m.tables[i].find_column(&c).unwrap().ty.clone();
                let default = if self.rng.chance(30) {
                    None
                } else {
                    Some(self.default_for(m, &ty))
                };
                let what = format!("default {default:?} on {c}");
                m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap()
                    .default = default;
                step(what)
            }
            24 => {
                let i = self.table(m)?;
                let c = self.column(&m.tables[i], |c| {
                    // Already NOT NULL: drizzle-kit adds the identity without SET NOT NULL first.
                    is_int(&c.ty) && plain(c) && c.default.is_none() && c.not_null
                })?;
                let kind = if self.rng.chance(50) {
                    IdentityKind::Always
                } else {
                    IdentityKind::ByDefault
                };
                let col = m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap();
                *col = col.clone().identity(kind);
                step(format!("add identity {kind:?} to {c}"))
            }
            25 => {
                let i = self.table(m)?;
                let c = self.column(&m.tables[i], |c| c.identity.is_some())?;
                let drop = self.rng.chance(50);
                let col = m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap();
                col.identity = match col.identity {
                    _ if drop => None,
                    Some(IdentityKind::Always) => Some(IdentityKind::ByDefault),
                    _ => Some(IdentityKind::Always),
                };
                step(format!("identity {:?} on {c}", col.identity))
            }
            26 => {
                let i = self.table(m)?;
                let c = self.column(&m.tables[i], |c| c.generated.is_some())?;
                m.tables[i]
                    .columns
                    .iter_mut()
                    .find(|x| x.name == c)
                    .unwrap()
                    .generated = None;
                step(format!("drop expression of {c}"))
            }
            27 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                if let Some(k) = &t.primary_key {
                    if k.columns.iter().any(|c| referenced(m, &t.name, c)) {
                        return None;
                    }
                    m.tables[i].primary_key = None;
                    return step(format!("drop primary key of {}", m.tables[i].name));
                }
                let c = self.column(t, |c| {
                    c.generated.is_none() && !matches!(c.ty, SqlType::Array(_))
                })?;
                let name = if self.rng.chance(50) {
                    format!("{}_pkey", t.name.name)
                } else {
                    self.name("pk")
                };
                let t = &mut m.tables[i];
                t.columns.iter_mut().find(|x| x.name == c).unwrap().not_null = true;
                t.primary_key = Some(PrimaryKey::new([c.clone()]).named(name));
                step(format!("add primary key on {c} of {}", t.name))
            }
            28 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                if !t.uniques.is_empty() && self.rng.chance(40) {
                    let u = t.uniques[self.rng.below(t.uniques.len())].name.clone();
                    m.tables[i].uniques.retain(|x| x.name != u);
                    return step(format!("drop unique {u}"));
                }
                let c = self.column(t, |_| true)?;
                let named = format!("{}_{c}_key", t.name.name);
                let taken = t.uniques.iter().any(|u| u.name == named)
                    || t.indexes.iter().any(|x| x.name == named);
                let mut u =
                    Unique::new([c.clone()]).named(if taken { self.name("u") } else { named });
                if self.rng.chance(30) {
                    u = u.nulls_not_distinct();
                }
                let what = format!("add unique {} on {c}", u.name);
                m.tables[i].uniques.push(u);
                step(what)
            }
            29 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                if !t.checks.is_empty() && self.rng.chance(40) {
                    let k = t.checks[self.rng.below(t.checks.len())].name.clone();
                    m.tables[i].checks.retain(|x| x.name != k);
                    return step(format!("drop check {k}"));
                }
                let c = t.columns[self.rng.below(t.columns.len().max(1))].clone();
                let k = Check::new(self.name("ck"), Self::check_for(&c));
                let what = format!("add check {k:?}");
                m.tables[i].checks.push(k);
                step(what)
            }
            30 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                if !t.foreign_keys.is_empty() && self.rng.chance(40) {
                    let f = t.foreign_keys[self.rng.below(t.foreign_keys.len())]
                        .name
                        .clone();
                    m.tables[i].foreign_keys.retain(|x| x.name != f);
                    return step(format!("drop foreign key {f}"));
                }
                let target = &m.tables[self.table(m)?];
                let pk = target
                    .primary_key
                    .as_ref()
                    .filter(|k| k.columns.len() == 1)?
                    .columns[0]
                    .clone();
                let ty = target.find_column(&pk).unwrap().ty.clone();
                let c = self.column(t, |c| c.ty == ty && c.generated.is_none())?;
                let actions = [
                    ReferentialAction::NoAction,
                    ReferentialAction::Cascade,
                    ReferentialAction::Restrict,
                    ReferentialAction::SetNull,
                ];
                let f = ForeignKey::new([c.clone()], target.name.clone(), [pk])
                    .named(self.name("fk"))
                    .on_delete(*self.rng.pick(&actions).unwrap())
                    .on_update(*self.rng.pick(&actions).unwrap());
                let what = format!("add foreign key {f:?}");
                m.tables[i].foreign_keys.push(f);
                step(what)
            }
            31 => {
                let i = self.table(m)?;
                let t = &m.tables[i];
                if !t.indexes.is_empty() && self.rng.chance(40) {
                    let x = t.indexes[self.rng.below(t.indexes.len())].name.clone();
                    m.tables[i].indexes.retain(|y| y.name != x);
                    return step(format!("drop index {x}"));
                }
                let mut columns = Vec::new();
                for _ in 0..=self.rng.below(2) {
                    let c = self.column(t, |c| c.ty != SqlType::Jsonb)?;
                    if !columns.contains(&c) {
                        columns.push(c);
                    }
                }
                let name = if self.rng.chance(50) {
                    format!("{}_{}", t.name.name, self.name("i"))
                } else {
                    self.name("i")
                };
                let keys = columns.iter().map(|c| {
                    let k = IndexColumn::column(c.clone());
                    if self.rng.chance(30) { k.desc() } else { k }
                });
                let mut x = Index::new(name, keys.collect::<Vec<_>>());
                if self.rng.chance(20) {
                    x = x.unique();
                }
                if self.rng.chance(20) {
                    x = x.where_clause(format!("{} IS NOT NULL", quoted(&columns[0])));
                }
                let what = format!("create index {x:?}");
                m.tables[i].indexes.push(x);
                step(what)
            }
            32 => {
                let name = ObjectName::new(self.schema(m), self.name("v"));
                m.objects.push(self.view(&name));
                step(format!("create view {name}"))
            }
            _ => {
                let i = self.rng.below(m.objects.len().max(1));
                let name = m.objects.get(i)?.name.clone();
                if self.rng.chance(50) {
                    m.objects.remove(i);
                    step(format!("drop view {name}"))
                } else {
                    m.objects[i] = self.view(&name);
                    step(format!("redefine view {name}"))
                }
            }
        }
    }

    /// A view that depends on nothing (drizzle-kit knows views, not other raw SQL).
    fn view(&mut self, name: &ObjectName) -> SqlObject {
        let q = qualified(name);
        let n = self.rng.below(1000);
        SqlObject::new(
            name.clone(),
            SqlObjectKind::View,
            format!("CREATE VIEW {q} AS SELECT {n} AS x"),
        )
        .drop_sql(format!("DROP VIEW {q}"))
    }

    fn sequence_options(&mut self, q: &mut Sequence) {
        let start = i64::try_from(1 + self.rng.below(50)).unwrap();
        q.increment = self
            .rng
            .chance(60)
            .then(|| i64::try_from(1 + self.rng.below(5)).unwrap());
        q.min_value = self.rng.chance(40).then_some(1);
        q.max_value = self.rng.chance(40).then_some(100_000);
        q.start = self.rng.chance(60).then_some(start);
        q.cache = self
            .rng
            .chance(30)
            .then(|| i64::try_from(1 + self.rng.below(10)).unwrap());
        // Never back to NO CYCLE: drizzle-kit 0.31 omits it from ALTER SEQUENCE, so the sequence keeps cycling.
        q.cycle |= self.rng.chance(20);
    }

    /// A new name for `old`: in the same schema (a `renamed_from` hint for tables and enums) or moved to another one.
    fn moved(&mut self, m: &Model, old: &ObjectName, prefix: &str) -> ObjectName {
        let schema = if self.rng.chance(70) {
            old.schema.clone()
        } else {
            self.schema(m)
        };
        let name = if schema != old.schema && self.rng.chance(50) {
            old.name.clone()
        } else {
            self.name(prefix)
        };
        ObjectName::new(schema, name)
    }

    fn renamed(old: &ObjectName, new: &ObjectName) -> Step {
        Step {
            what: format!("rename {old} to {new}"),
            renames: vec![Rename {
                from: old.to_string(),
                to: new.to_string(),
                drizzle: format!("{old}>{new}"),
            }],
        }
    }
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

/// The JavaScript that makes `pg.<public>(..)` in `public` or `o["schema s"].<method>(..)` elsewhere.
fn maker(schema: &str, public: &str, method: &str) -> String {
    if schema == ObjectName::PUBLIC {
        format!("pg.{public}")
    } else {
        format!("o[{}].{method}", js(&format!("schema {schema}")))
    }
}

fn type_js(ty: &SqlType, n: &str) -> String {
    match ty {
        SqlType::SmallInt => format!("pg.smallint({n})"),
        SqlType::Integer => format!("pg.integer({n})"),
        SqlType::BigInt => format!("pg.bigint({n}, {{ mode: 'number' }})"),
        SqlType::Text => format!("pg.text({n})"),
        SqlType::Varchar(Some(l)) => format!("pg.varchar({n}, {{ length: {l} }})"),
        SqlType::Boolean => format!("pg.boolean({n})"),
        SqlType::Timestamp {
            precision: Some(p),
            with_time_zone,
        } => {
            format!("pg.timestamp({n}, {{ precision: {p}, withTimezone: {with_time_zone} }})")
        }
        SqlType::Jsonb => format!("pg.jsonb({n})"),
        SqlType::Uuid => format!("pg.uuid({n})"),
        SqlType::Enum(e) => format!("o[{}]({n})", js(&format!("enum {e}"))),
        SqlType::Array(inner) => format!("{}.array()", type_js(inner, n)),
        other => panic!("no Drizzle mapping for {other}"),
    }
}

fn action_js(a: ReferentialAction) -> &'static str {
    match a {
        ReferentialAction::NoAction => "no action",
        ReferentialAction::Restrict => "restrict",
        ReferentialAction::Cascade => "cascade",
        ReferentialAction::SetNull => "set null",
        ReferentialAction::SetDefault => "set default",
        other => panic!("no Drizzle mapping for {other:?}"),
    }
}

/// The same schema written with Drizzle: an ES module whose default export takes `drizzle-orm/pg-core` and `sql` and
/// returns the schema's exports (`tests/drizzle/driver.mjs`).
fn to_drizzle(m: &Model) -> String {
    let mut out = String::from("export default (pg, sql) => {\n  const o = {};\n");
    let cols = |names: &[String], table: &str| {
        names
            .iter()
            .map(|c| format!("{table}[{}]", js(c)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for s in &m.schemas {
        writeln!(
            out,
            "  o[{}] = pg.pgSchema({});",
            js(&format!("schema {s}")),
            js(s)
        )
        .unwrap();
    }
    for e in &m.enums {
        let labels: Vec<_> = e.values.iter().map(|l| js(l)).collect();
        let make = maker(&e.name.schema, "pgEnum", "enum");
        writeln!(
            out,
            "  o[{}] = {make}({}, [{}]);",
            js(&format!("enum {}", e.name)),
            js(&e.name.name),
            labels.join(", ")
        )
        .unwrap();
    }
    for q in &m.sequences {
        let mut options = Vec::new();
        for (key, value) in [
            ("startWith", q.start),
            ("increment", q.increment),
            ("minValue", q.min_value),
            ("maxValue", q.max_value),
            ("cache", q.cache),
        ] {
            if let Some(v) = value {
                options.push(format!("{key}: {v}"));
            }
        }
        if q.cycle {
            options.push("cycle: true".into());
        }
        let make = maker(&q.name.schema, "pgSequence", "sequence");
        writeln!(
            out,
            "  o[{}] = {make}({}, {{ {} }});",
            js(&format!("sequence {}", q.name)),
            js(&q.name.name),
            options.join(", ")
        )
        .unwrap();
    }
    for t in &m.tables {
        let mut columns = Vec::new();
        for c in &t.columns {
            let mut s = type_js(&c.ty, &js(&c.name));
            if c.not_null {
                s.push_str(".notNull()");
            }
            match &c.default {
                Some(DefaultValue::Literal(Literal::Int(i))) => write!(s, ".default({i})").unwrap(),
                Some(DefaultValue::Literal(Literal::Bool(b))) => {
                    write!(s, ".default({b})").unwrap();
                }
                Some(DefaultValue::Literal(Literal::Text(v))) => {
                    write!(s, ".default({})", js(v)).unwrap();
                }
                Some(DefaultValue::Sql(e)) => write!(s, ".default(sql.raw({}))", js(e)).unwrap(),
                None => {}
                Some(other) => panic!("no Drizzle mapping for {other:?}"),
            }
            if let Some(g) = &c.generated {
                write!(s, ".generatedAlwaysAs(sql.raw({}))", js(g)).unwrap();
            }
            match c.identity {
                Some(IdentityKind::Always) => s.push_str(".generatedAlwaysAsIdentity()"),
                Some(IdentityKind::ByDefault) => s.push_str(".generatedByDefaultAsIdentity()"),
                _ => {}
            }
            columns.push(format!("{}: {s}", js(&c.name)));
        }
        let mut extra = Vec::new();
        if let Some(k) = &t.primary_key {
            extra.push(format!(
                "pg.primaryKey({{ name: {}, columns: [{}] }})",
                js(&k.name),
                cols(&k.columns, "t")
            ));
        }
        for u in &t.uniques {
            let nnd = if u.nulls_not_distinct {
                ".nullsNotDistinct()"
            } else {
                ""
            };
            extra.push(format!(
                "pg.unique({}).on({}){nnd}",
                js(&u.name),
                cols(&u.columns, "t")
            ));
        }
        for k in &t.checks {
            extra.push(format!(
                "pg.check({}, sql.raw({}))",
                js(&k.name),
                js(&k.expression)
            ));
        }
        for f in &t.foreign_keys {
            let target = format!("o[{}]", js(&format!("table {}", f.references)));
            extra.push(format!(
                "pg.foreignKey({{ name: {}, columns: [{}], foreignColumns: [{}] }}).onDelete({}).onUpdate({})",
                js(&f.name),
                cols(&f.columns, "t"),
                cols(&f.referenced_columns, &target),
                js(action_js(f.on_delete)),
                js(action_js(f.on_update)),
            ));
        }
        for x in &t.indexes {
            let keys: Vec<_> = x
                .columns
                .iter()
                .map(|k| {
                    let IndexKey::Column(c) = &k.key else {
                        panic!("no Drizzle mapping for {k:?}")
                    };
                    // Drizzle's `desc()` alone means NULLS LAST; PostgreSQL's DESC means NULLS FIRST.
                    let order = if k.order == SortOrder::Desc {
                        "desc().nullsFirst()"
                    } else {
                        "asc().nullsLast()"
                    };
                    format!("t[{}].{order}", js(c))
                })
                .collect();
            let make = if x.unique { "uniqueIndex" } else { "index" };
            let mut s = format!("pg.{make}({}).on({})", js(&x.name), keys.join(", "));
            if let Some(w) = &x.where_clause {
                write!(s, ".where(sql.raw({}))", js(w)).unwrap();
            }
            extra.push(s);
        }
        let rls = if t.rls_enabled { ".enableRLS()" } else { "" };
        let make = maker(&t.name.schema, "pgTable", "table");
        writeln!(
            out,
            "  o[{}] = {make}({}, {{ {} }}, (t) => [{}]){rls};",
            js(&format!("table {}", t.name)),
            js(&t.name.name),
            columns.join(", "),
            extra.join(", "),
        )
        .unwrap();
    }
    for v in &m.objects {
        let select = v.create.split_once(" AS ").unwrap().1;
        let make = maker(&v.name.schema, "pgView", "view");
        writeln!(
            out,
            "  o[{}] = {make}({}, {{ x: pg.integer('x') }}).as(sql.raw({}));",
            js(&format!("view {}", v.name)),
            js(&v.name.name),
            js(select)
        )
        .unwrap();
    }
    out.push_str("  return o;\n};\n");
    out
}

/// The name of a change kind (`AddColumn`), from its `Debug` text.
fn kind(change: &generate::Change) -> String {
    format!("{change:?}")
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect()
}

fn server() -> Option<Config> {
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
    Some(config)
}

fn fresh_database(server: &Config, name: &str) -> Client {
    let mut admin = server.connect(NoTls).unwrap();
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let mut config = server.clone();
    config.dbname(name);
    config.connect(NoTls).unwrap()
}

fn apply(client: &mut Client, sql: &str) -> Result<(), postgres::Error> {
    let mut tx = client.transaction()?;
    tx.batch_execute(sql)?;
    tx.commit()
}

fn schema_lines(client: &mut Client) -> BTreeSet<String> {
    catalog::dump(client)
        .unwrap()
        .into_iter()
        .filter(|l| !catalog::is_drift(l))
        .collect()
}

struct Planned {
    what: String,
    sql: String,
    module: String,
    renames: Vec<String>,
}

#[test]
fn diesel_kit_and_drizzle_kit_build_the_same_database() {
    let Some(server) = server() else { return };
    let harness = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/drizzle");
    if !harness.join("node_modules/drizzle-kit").exists() {
        // CI (strict) must not pass by skipping.
        let strict = std::env::var("DIESEL_KIT_STRICT").is_ok_and(|v| v == "1");
        assert!(!strict, "run `npm ci` in {}", harness.display());
        eprintln!("skipped: run `npm ci` in {}", harness.display());
        return;
    }
    let seed =
        std::env::var("DIESEL_KIT_DRIZZLE_SEED").map_or(DEFAULT_SEED, |s| s.parse().unwrap());
    let steps =
        std::env::var("DIESEL_KIT_DRIZZLE_STEPS").map_or(DEFAULT_STEPS, |s| s.parse().unwrap());
    eprintln!("drizzle differential: seed {seed}, {steps} steps");

    // The walk, planned by diesel-kit first (the driver then runs drizzle-kit over all steps at once).
    let mut walk = Walk {
        rng: Rng(seed),
        counter: 0,
    };
    let mut model = Model::new();
    let mut snapshot: Option<Snapshot> = None;
    let mut planned = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    while planned.len() < steps {
        let mut next = model.clone();
        for t in &mut next.tables {
            t.renamed_from = None;
            t.columns.iter_mut().for_each(|c| c.renamed_from = None);
        }
        next.enums.iter_mut().for_each(|e| e.renamed_from = None);
        let Some(step) = walk.mutate(&mut next) else {
            continue;
        };
        let migration = generate::plan(snapshot.as_ref(), &next, Some(&mut Answers(&step.renames)))
            .unwrap_or_else(|e| {
                panic!(
                    "step {}: {}: diesel-kit refused it: {e:?}",
                    planned.len() + 1,
                    step.what
                )
            });
        let Some(migration) = migration else { continue };
        for c in &migration.changes {
            *seen.entry(kind(c)).or_default() += 1;
        }
        planned.push(Planned {
            what: step.what,
            sql: migration.sql,
            module: to_drizzle(&next),
            renames: step.renames.into_iter().map(|r| r.drizzle).collect(),
        });
        snapshot = Some(migration.snapshot);
        model = next;
    }

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("drizzle_differential");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut driver_steps = Vec::new();
    for (i, p) in planned.iter().enumerate() {
        let module = dir.join(format!("{:04}.drizzle.mjs", i + 1));
        std::fs::write(&module, &p.module).unwrap();
        std::fs::write(dir.join(format!("{:04}.diesel-kit.sql", i + 1)), &p.sql).unwrap();
        driver_steps.push(serde_json::json!({ "module": module, "renames": p.renames }));
    }
    let (steps_file, out_file) = (dir.join("steps.json"), dir.join("drizzle-kit.json"));
    std::fs::write(&steps_file, serde_json::to_string(&driver_steps).unwrap()).unwrap();
    let status = Command::new("node")
        .arg(harness.join("driver.mjs"))
        .args([&steps_file, &out_file])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("driver.log")).unwrap())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "drizzle-kit driver failed, see {}",
        dir.join("driver.log").display()
    );
    let drizzle: Vec<Vec<String>> =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();

    let mut diesel_db = fresh_database(&server, "dk_drizzle_diesel");
    let mut drizzle_db = fresh_database(&server, "dk_drizzle_drizzle");
    for (i, (p, statements)) in planned.iter().zip(&drizzle).enumerate() {
        let n = i + 1;
        let drizzle_sql = statements.join("\n");
        std::fs::write(dir.join(format!("{n:04}.drizzle-kit.sql")), &drizzle_sql).unwrap();
        let context = || {
            format!(
                "step {n} (seed {seed}): {}\n-- diesel-kit:\n{}\n-- drizzle-kit:\n{drizzle_sql}\n(files in {})",
                p.what,
                p.sql,
                dir.display()
            )
        };
        if let Err(e) = apply(&mut diesel_db, &p.sql) {
            panic!("diesel-kit's migration failed: {e:?}\n{}", context());
        }
        if let Err(e) = apply(&mut drizzle_db, &drizzle_sql) {
            panic!("drizzle-kit's migration failed: {e:?}\n{}", context());
        }
        let (a, b) = (schema_lines(&mut diesel_db), schema_lines(&mut drizzle_db));
        if a != b {
            let mut diff = String::new();
            for l in a.difference(&b) {
                writeln!(diff, "only after diesel-kit:  {l}").unwrap();
            }
            for l in b.difference(&a) {
                writeln!(diff, "only after drizzle-kit: {l}").unwrap();
            }
            panic!("the databases differ\n{diff}{}", context());
        }
    }

    for k in seen.keys() {
        assert!(
            KINDS.contains(&k.as_str()),
            "unknown change kind {k}: add it to KINDS and to the walk"
        );
    }
    let missing: Vec<_> = KINDS
        .iter()
        .filter(|k| !seen.contains_key(**k))
        .collect();
    eprintln!("change kinds seen: {seen:?}");
    assert!(
        missing.is_empty(),
        "the walk never produced {missing:?}: raise the steps or extend the walk"
    );
}
