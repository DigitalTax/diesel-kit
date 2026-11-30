//! The pure diff: two canonical models in, an ordered list of [`Change`]s out. See `docs/generate.md` for the rules.

use std::collections::BTreeSet;
use std::fmt::{Debug, Display};

use super::render::{effective_uniques, recreate_old_name, using_needed};
use super::{
    AmbiguousRename, Change, GenerateError, RenameAnswer, RenameKind, RenameRequest, RenameResolver,
};
use crate::model::{
    Check, Column, DefaultValue, ForeignKey, Index, IndexKey, Literal, Model, ObjectName,
    PrimaryKey, SqlObject, SqlType, Table, Unique,
};
use crate::snapshot::Snapshot;
use crate::sqlnorm;

/// Diffs `old` against `new` (`renamed_from` hints are read from `new`; snapshots never store them).
///
/// Both models are canonicalized first (the same normalization snapshots use), so a model read from a snapshot and a
/// model built in code compare equal when they mean the same. Deterministic: the same inputs give the same list.
///
/// # Errors
/// Ambiguous renames without a resolver, a bad resolver answer, raw objects without `drop` SQL that must be dropped,
/// or raw objects depending on each other in a loop.
pub fn diff(
    old: &Model,
    new: &Model,
    resolver: Option<&mut dyn RenameResolver>,
) -> Result<Vec<Change>, GenerateError> {
    let raw = new;
    let new = Snapshot::new(raw, None)?.model;
    let mut old = Snapshot::new(old, None)?.model;
    let mut renamer = Renamer {
        resolver,
        ambiguous: Vec::new(),
        bad: None,
        conflicts: Vec::new(),
    };
    let mut out = Out::default();

    for s in new.schemas.iter().filter(|s| !old.schemas.contains(s)) {
        out.create_schemas.push(Change::CreateSchema(s.clone()));
    }
    for s in old.schemas.iter().filter(|s| !new.schemas.contains(s)) {
        out.drop_schemas.push(Change::DropSchema(s.clone()));
    }

    resolve_renames(&mut old, &new, raw, &mut renamer, &mut out);
    if !renamer.conflicts.is_empty() {
        return Err(GenerateError::RenameConflict(renamer.conflicts));
    }
    if let Some(bad) = renamer.bad {
        return Err(GenerateError::BadRenameAnswer(bad));
    }
    if !renamer.ambiguous.is_empty() {
        return Err(GenerateError::AmbiguousRenames(renamer.ambiguous));
    }

    let recreated = diff_enums(&old, &new, &mut out);
    diff_sequences(&old, &new, &mut out);
    // The first run only finds which tables change shape (raw objects that depend on them are recreated); the
    // second one knows which expressions use a recreated function and rebuilds them around it.
    let affected = diff_tables(
        &old,
        &new,
        &recreated,
        &Forced::default(),
        &mut Out::default(),
    );
    let recreate = recreated_objects(&old, &new, &recreated, &affected)?;
    let forced = forced_dependents(&old, &new, &recreate);
    diff_tables(&old, &new, &recreated, &forced, &mut out);
    emit_objects(&old, &new, &recreate, &forced.mid, &mut out)?;
    reorder_reused_names(&old, &new, &mut out)?;
    let changes = out.flatten();
    check_enum_labels(&new, &changes)?;
    Ok(changes)
}

/// The changes by phase; [`Out::flatten`] is the ordering strategy.
#[derive(Default)]
struct Out {
    drop_objects: Vec<Change>,
    create_schemas: Vec<Change>,
    renames: Vec<Change>,
    early_drops: Vec<Change>,
    renames2: Vec<Change>,
    enums: Vec<Change>,
    sequences: Vec<Change>,
    objects_early: Vec<Change>,
    drop_fks: Vec<Change>,
    drop_constraints: Vec<Change>,
    drop_expressions: Vec<Change>,
    drop_columns: Vec<Change>,
    create_tables: Vec<Change>,
    alter_columns: Vec<Change>,
    mid_drop: Vec<Change>,
    mid_create: Vec<Change>,
    after_mid: Vec<Change>,
    add_columns: Vec<Change>,
    add_keys: Vec<Change>,
    create_indexes: Vec<Change>,
    add_fks: Vec<Change>,
    rls: Vec<Change>,
    objects_late: Vec<Change>,
    drop_tables: Vec<Change>,
    drop_objects_late: Vec<Change>,
    drop_enums: Vec<Change>,
    drop_sequences: Vec<Change>,
    drop_schemas: Vec<Change>,
}

impl Out {
    fn flatten(self) -> Vec<Change> {
        [
            self.drop_objects,
            self.create_schemas,
            self.renames,
            self.early_drops,
            self.renames2,
            self.enums,
            self.sequences,
            self.objects_early,
            self.drop_fks,
            self.drop_constraints,
            self.drop_expressions,
            self.drop_columns,
            self.create_tables,
            self.alter_columns,
            self.mid_drop,
            self.mid_create,
            self.after_mid,
            self.add_columns,
            self.add_keys,
            self.create_indexes,
            self.add_fks,
            self.rls,
            self.objects_late,
            self.drop_tables,
            self.drop_objects_late,
            self.drop_enums,
            self.drop_sequences,
            self.drop_schemas,
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Renames

struct Renamer<'a> {
    resolver: Option<&'a mut dyn RenameResolver>,
    ambiguous: Vec<AmbiguousRename>,
    bad: Option<String>,
    conflicts: Vec<String>,
}

impl Renamer<'_> {
    /// Pairs created items with dropped ones: `hinted` (from `renamed_from`) first, then the resolver; with no
    /// resolver, what is left on both sides is ambiguous. Returns `(from, to)`.
    fn pair<K: Clone + PartialEq + Display>(
        &mut self,
        kind: RenameKind,
        scope: Option<&str>,
        created: &[K],
        dropped: &[K],
        hinted: impl Fn(&K) -> Option<K>,
    ) -> Vec<(K, K)> {
        let mut pairs = Vec::new();
        let mut free: Vec<K> = dropped.to_vec();
        let mut open = Vec::new();
        for c in created {
            match hinted(c).and_then(|h| free.iter().position(|d| *d == h)) {
                Some(pos) => pairs.push((free.remove(pos), c.clone())),
                None => open.push(c),
            }
        }
        for c in open {
            if free.is_empty() {
                break;
            }
            let candidates: Vec<String> = free.iter().map(ToString::to_string).collect();
            let created = c.to_string();
            let Some(resolver) = self.resolver.as_deref_mut() else {
                self.ambiguous.push(AmbiguousRename {
                    kind,
                    scope: scope.map(str::to_owned),
                    created,
                    candidates,
                });
                continue;
            };
            let request = RenameRequest {
                kind,
                scope,
                created: &created,
                candidates: &candidates,
            };
            match resolver.resolve(&request) {
                RenameAnswer::Create => {}
                RenameAnswer::RenameFrom(i) if i < free.len() => {
                    pairs.push((free.remove(i), c.clone()));
                }
                RenameAnswer::RenameFrom(i) => {
                    self.bad = Some(format!(
                        "{kind} `{created}`: candidate {i} of {}",
                        candidates.len()
                    ));
                }
            }
        }
        pairs
    }

    /// Indexes, constraints and sequences: a created item and a dropped one with the same definition (only the name
    /// differs). `auto` (the table was renamed) pairs them without asking; otherwise only a resolver can.
    /// Returns `(index into added, index into removed)`.
    fn by_shape(
        &mut self,
        kind: RenameKind,
        scope: Option<&str>,
        added: &[(String, String)],
        removed: &[(String, String)],
        auto: bool,
    ) -> Vec<(usize, usize)> {
        let mut taken = BTreeSet::new();
        let mut pairs = Vec::new();
        for (ai, (name, shape)) in added.iter().enumerate() {
            let matches: Vec<usize> = (0..removed.len())
                .filter(|ri| !taken.contains(ri) && removed.get(*ri).is_some_and(|r| r.1 == *shape))
                .collect();
            let chosen = if auto {
                matches.first().copied()
            } else if let Some(resolver) =
                self.resolver.as_deref_mut().filter(|_| !matches.is_empty())
            {
                let candidates: Vec<String> = matches
                    .iter()
                    .filter_map(|i| removed.get(*i))
                    .map(|r| r.0.clone())
                    .collect();
                let request = RenameRequest {
                    kind,
                    scope,
                    created: name,
                    candidates: &candidates,
                };
                match resolver.resolve(&request) {
                    RenameAnswer::Create => None,
                    RenameAnswer::RenameFrom(i) => {
                        let pick = matches.get(i).copied();
                        if pick.is_none() {
                            self.bad = Some(format!(
                                "{kind} `{name}`: candidate {i} of {}",
                                candidates.len()
                            ));
                        }
                        pick
                    }
                }
            } else {
                None
            };
            if let Some(ri) = chosen {
                taken.insert(ri);
                pairs.push((ai, ri));
            }
        }
        pairs
    }
}

fn map_type(ty: &mut SqlType, from: &ObjectName, to: &ObjectName) {
    match ty {
        SqlType::Enum(n) if n == from => *n = to.clone(),
        SqlType::Array(inner) => map_type(inner, from, to),
        _ => {}
    }
}

fn rename_depends(objects: &mut [SqlObject], from: &ObjectName, to: &ObjectName) {
    for o in objects {
        for d in &mut o.depends_on {
            if d == from {
                *d = to.clone();
            }
        }
    }
}

fn apply_table_rename(old: &mut Model, from: &ObjectName, to: &ObjectName) {
    for t in &mut old.tables {
        if t.name == *from {
            t.name = to.clone();
        }
        for fk in &mut t.foreign_keys {
            if fk.references == *from {
                fk.references = to.clone();
            }
        }
    }
    rename_depends(&mut old.objects, from, to);
}

fn apply_enum_rename(old: &mut Model, from: &ObjectName, to: &ObjectName) {
    for e in &mut old.enums {
        if e.name == *from {
            e.name = to.clone();
        }
    }
    for c in old.tables.iter_mut().flat_map(|t| &mut t.columns) {
        map_type(&mut c.ty, from, to);
    }
    rename_depends(&mut old.objects, from, to);
}

fn rename_in(list: &mut [String], from: &str, to: &str) {
    for c in list {
        if c == from {
            to.clone_into(c);
        }
    }
}

fn apply_column_rename(old: &mut Model, table: &ObjectName, from: &str, to: &str) {
    for t in &mut old.tables {
        if t.name == *table {
            for c in &mut t.columns {
                if c.name == from {
                    to.clone_into(&mut c.name);
                }
            }
            if let Some(pk) = &mut t.primary_key {
                rename_in(&mut pk.columns, from, to);
            }
            for u in &mut t.uniques {
                rename_in(&mut u.columns, from, to);
            }
            for i in &mut t.indexes {
                rename_in(&mut i.include, from, to);
                for c in &mut i.columns {
                    if matches!(&c.key, IndexKey::Column(n) if n == from) {
                        c.key = IndexKey::Column(to.to_owned());
                    }
                }
            }
            for f in &mut t.foreign_keys {
                rename_in(&mut f.columns, from, to);
            }
            // PostgreSQL rewrites expressions on `RENAME COLUMN`; do the same so they compare equal to the new text.
            let rewrite = |e: &mut String| {
                if let Some(r) = sqlnorm::rename_column(e, from, to) {
                    *e = r;
                }
            };
            t.checks.iter_mut().for_each(|c| rewrite(&mut c.expression));
            t.columns
                .iter_mut()
                .filter_map(|c| c.generated.as_mut())
                .for_each(rewrite);
            for i in &mut t.indexes {
                i.where_clause.as_mut().into_iter().for_each(rewrite);
                for c in &mut i.columns {
                    if let IndexKey::Expression(e) = &mut c.key {
                        rewrite(e);
                    }
                }
            }
        }
        for f in &mut t.foreign_keys {
            if f.references == *table {
                rename_in(&mut f.referenced_columns, from, to);
            }
        }
    }
}

fn shape<T: Clone + Debug>(item: &T, clear: impl Fn(&mut T)) -> String {
    let mut c = item.clone();
    clear(&mut c);
    format!("{c:?}")
}

/// `(name, definition without the name)` of every named constraint of the table.
fn constraint_shapes(t: &Table) -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Some(k) = &t.primary_key {
        v.push((k.name.clone(), shape(k, |k| k.name.clear())));
    }
    v.extend(
        t.uniques
            .iter()
            .map(|u| (u.name.clone(), shape(u, |u| u.name.clear()))),
    );
    v.extend(
        t.checks
            .iter()
            .map(|c| (c.name.clone(), shape(c, |c| c.name.clear()))),
    );
    v.extend(
        t.foreign_keys
            .iter()
            .map(|f| (f.name.clone(), shape(f, |f| f.name.clear()))),
    );
    v
}

fn rename_constraint(t: &mut Table, from: &str, to: &str) {
    let set = |name: &mut String| {
        if name == from {
            to.clone_into(name);
        }
    };
    if let Some(k) = &mut t.primary_key {
        set(&mut k.name);
    }
    t.uniques.iter_mut().for_each(|u| set(&mut u.name));
    t.checks.iter_mut().for_each(|c| set(&mut c.name));
    t.foreign_keys.iter_mut().for_each(|f| set(&mut f.name));
}

type Shapes = Vec<(String, String)>;

fn split_new_gone(new: &[(String, String)], old: &[(String, String)]) -> (Shapes, Shapes) {
    let added = new
        .iter()
        .filter(|n| !old.iter().any(|o| o.0 == n.0))
        .cloned()
        .collect();
    let removed = old
        .iter()
        .filter(|o| !new.iter().any(|n| n.0 == o.0))
        .cloned()
        .collect();
    (added, removed)
}

#[allow(
    clippy::too_many_lines,
    reason = "one block per kind of item, in the order renames apply"
)]
fn resolve_renames(
    old: &mut Model,
    new: &Model,
    raw: &Model,
    renamer: &mut Renamer<'_>,
    out: &mut Out,
) {
    // `renamed_from` onto a name that already exists (a swap, or the old item is dropped and its name reused): the
    // renames would need temporary names, so it is refused instead of guessed.
    for e in &new.enums {
        if let Some(h) = raw.find_enum(&e.name).and_then(|r| r.renamed_from.as_ref()) {
            let from = ObjectName::new(e.name.schema.clone(), h.clone());
            if old.find_enum(&e.name).is_some() && old.find_enum(&from).is_some() {
                renamer.conflicts.push(format!(
                    "enum {} cannot be renamed from `{h}`: the name is in use",
                    e.name
                ));
            }
        }
    }
    for t in &new.tables {
        if let Some(h) = raw
            .find_table(&t.name)
            .and_then(|r| r.renamed_from.as_ref())
        {
            let from = ObjectName::new(t.name.schema.clone(), h.clone());
            if old.find_table(&t.name).is_some() && old.find_table(&from).is_some() {
                renamer.conflicts.push(format!(
                    "table {} cannot be renamed from `{h}`: the name is in use",
                    t.name
                ));
            }
        }
    }

    // Enums.
    let created: Vec<ObjectName> = new
        .enums
        .iter()
        .filter(|e| old.find_enum(&e.name).is_none())
        .map(|e| e.name.clone())
        .collect();
    let dropped: Vec<ObjectName> = old
        .enums
        .iter()
        .filter(|e| new.find_enum(&e.name).is_none())
        .map(|e| e.name.clone())
        .collect();
    let hint = |n: &ObjectName| {
        let h = raw.find_enum(n)?.renamed_from.as_ref()?;
        Some(ObjectName::new(n.schema.clone(), h.clone()))
    };
    for (from, to) in renamer.pair(RenameKind::Enum, None, &created, &dropped, hint) {
        apply_enum_rename(old, &from, &to);
        out.renames.push(Change::RenameEnum { from, to });
    }

    // Tables.
    let created: Vec<ObjectName> = new
        .tables
        .iter()
        .filter(|t| old.find_table(&t.name).is_none())
        .map(|t| t.name.clone())
        .collect();
    let dropped: Vec<ObjectName> = old
        .tables
        .iter()
        .filter(|t| new.find_table(&t.name).is_none())
        .map(|t| t.name.clone())
        .collect();
    let hint = |n: &ObjectName| {
        let h = raw.find_table(n)?.renamed_from.as_ref()?;
        Some(ObjectName::new(n.schema.clone(), h.clone()))
    };
    let mut renamed_tables = BTreeSet::new();
    for (from, to) in renamer.pair(RenameKind::Table, None, &created, &dropped, hint) {
        apply_table_rename(old, &from, &to);
        renamed_tables.insert(to.clone());
        out.renames.push(Change::RenameTable { from, to });
    }

    // Sequences: only a resolver renames them (they have no `renamed_from`).
    let seq_shapes = |m: &Model, other: &Model| -> Vec<(ObjectName, String)> {
        m.sequences
            .iter()
            .filter(|s| !other.sequences.iter().any(|o| o.name == s.name))
            .map(|s| {
                (
                    s.name.clone(),
                    shape(s, |s| s.name = ObjectName::public("")),
                )
            })
            .collect()
    };
    let (added, removed) = (seq_shapes(new, old), seq_shapes(old, new));
    let named = |v: &[(ObjectName, String)]| {
        v.iter()
            .map(|(n, s)| (n.to_string(), s.clone()))
            .collect::<Vec<_>>()
    };
    for (ai, ri) in renamer.by_shape(
        RenameKind::Sequence,
        None,
        &named(&added),
        &named(&removed),
        false,
    ) {
        if let (Some((to, _)), Some((from, _))) = (added.get(ai), removed.get(ri)) {
            for s in &mut old.sequences {
                if s.name == *from {
                    s.name = to.clone();
                }
            }
            out.renames.push(Change::RenameSequence {
                from: from.clone(),
                to: to.clone(),
            });
        }
    }

    // Columns, then constraints and indexes, table by table.
    for nt in &new.tables {
        let Some(ot) = old.find_table(&nt.name) else {
            continue;
        };
        let created: Vec<String> = nt
            .columns
            .iter()
            .filter(|c| ot.find_column(&c.name).is_none())
            .map(|c| c.name.clone())
            .collect();
        let dropped: Vec<String> = ot
            .columns
            .iter()
            .filter(|c| nt.find_column(&c.name).is_none())
            .map(|c| c.name.clone())
            .collect();
        let raw_table = raw.find_table(&nt.name);
        for c in &nt.columns {
            let hinted = raw_table.and_then(|t| t.find_column(&c.name)?.renamed_from.as_ref());
            if let Some(h) = hinted
                && ot.find_column(&c.name).is_some()
                && ot.find_column(h).is_some()
            {
                renamer.conflicts.push(format!(
                    "column {}.{} cannot be renamed from `{h}`: the name is in use",
                    nt.name, c.name
                ));
            }
        }
        let hint = |c: &String| raw_table?.find_column(c)?.renamed_from.clone();
        let scope = nt.name.to_string();
        for (from, to) in renamer.pair(RenameKind::Column, Some(&scope), &created, &dropped, hint) {
            apply_column_rename(old, &nt.name, &from, &to);
            out.renames.push(Change::RenameColumn {
                table: nt.name.clone(),
                from,
                to,
            });
        }

        let Some(ot) = old.tables.iter_mut().find(|t| t.name == nt.name) else {
            continue;
        };
        let auto = renamed_tables.contains(&nt.name);
        let (added, removed) = split_new_gone(&constraint_shapes(nt), &constraint_shapes(ot));
        for (ai, ri) in
            renamer.by_shape(RenameKind::Constraint, Some(&scope), &added, &removed, auto)
        {
            if let (Some((to, _)), Some((from, _))) = (added.get(ai), removed.get(ri)) {
                rename_constraint(ot, from, to);
                out.renames2.push(Change::RenameConstraint {
                    table: nt.name.clone(),
                    from: from.clone(),
                    to: to.clone(),
                });
            }
        }
        let idx = |t: &Table| -> Vec<(String, String)> {
            t.indexes
                .iter()
                .map(|i| (i.name.clone(), shape(i, |i| i.name.clear())))
                .collect()
        };
        let (added, removed) = split_new_gone(&idx(nt), &idx(ot));
        for (ai, ri) in renamer.by_shape(RenameKind::Index, Some(&scope), &added, &removed, auto) {
            if let (Some((to, _)), Some((from, _))) = (added.get(ai), removed.get(ri)) {
                for i in &mut ot.indexes {
                    if i.name == *from {
                        i.name.clone_from(to);
                    }
                }
                out.renames2.push(Change::RenameIndex {
                    table: nt.name.clone(),
                    from: from.clone(),
                    to: to.clone(),
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Enums and sequences

/// `old` is in `new` in the same order: labels were only inserted.
fn only_inserted(old: &[String], new: &[String]) -> bool {
    let mut it = new.iter();
    old.iter().all(|o| it.any(|n| n == o))
}

/// Returns the enums that must be recreated.
fn diff_enums(old: &Model, new: &Model, out: &mut Out) -> BTreeSet<ObjectName> {
    let mut recreated = BTreeSet::new();
    for ne in &new.enums {
        match old.find_enum(&ne.name) {
            None => out.enums.push(Change::CreateEnum(ne.clone())),
            Some(oe) if oe.values == ne.values => {}
            Some(oe) if only_inserted(&oe.values, &ne.values) => {
                for (i, v) in ne.values.iter().enumerate() {
                    if oe.values.contains(v) {
                        continue;
                    }
                    let (before, after) = match (
                        i.checked_sub(1).and_then(|p| ne.values.get(p)),
                        oe.values.first(),
                    ) {
                        (Some(prev), _) => (None, Some(prev.clone())),
                        (None, Some(first)) => (Some(first.clone()), None),
                        (None, None) => (None, None),
                    };
                    out.enums.push(Change::AddEnumValue {
                        name: ne.name.clone(),
                        value: v.clone(),
                        before,
                        after,
                    });
                }
            }
            Some(_) => {
                recreated.insert(ne.name.clone());
                out.enums.push(Change::RecreateEnum(ne.clone()));
                out.drop_enums
                    .push(Change::DropEnum(recreate_old_name(&ne.name)));
            }
        }
    }
    for oe in old
        .enums
        .iter()
        .filter(|e| new.find_enum(&e.name).is_none())
    {
        out.drop_enums.push(Change::DropEnum(oe.name.clone()));
    }
    recreated
}

fn diff_sequences(old: &Model, new: &Model, out: &mut Out) {
    for ns in &new.sequences {
        match old.sequences.iter().find(|s| s.name == ns.name) {
            None => out.sequences.push(Change::CreateSequence(ns.clone())),
            Some(os) if os != ns => out.sequences.push(Change::AlterSequence(ns.clone())),
            Some(_) => {}
        }
    }
    for os in old
        .sequences
        .iter()
        .filter(|s| !new.sequences.iter().any(|n| n.name == s.name))
    {
        out.drop_sequences
            .push(Change::DropSequence(os.name.clone()));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Tables

fn element(ty: &SqlType) -> &SqlType {
    match ty {
        SqlType::Array(inner) => element(inner),
        other => other,
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent flags of one column change"
)]
struct ColumnDelta<'a> {
    old: &'a Column,
    new: &'a Column,
    ty_changed: bool,
    /// Generated expression added or changed: PostgreSQL cannot alter it, so the column is dropped and added.
    recreate: bool,
    /// The default calls a recreated function: dropped here, set again after the function exists.
    redo_default: bool,
    /// Generated -> plain while what it reads is dropped, retyped or recreated: `DROP EXPRESSION` runs first (the
    /// values stay), before the base column is touched.
    expr_early: bool,
}

struct TablePlan<'a> {
    old: &'a Table,
    new: &'a Table,
    dropped: Vec<&'a Column>,
    added: Vec<&'a Column>,
    altered: Vec<ColumnDelta<'a>>,
    rebuild_all: bool,
    rebuild_exprs: bool,
}

struct Keys<'a> {
    drop_pk: Vec<&'a PrimaryKey>,
    add_pk: Vec<&'a PrimaryKey>,
    drop_unique: Vec<&'a Unique>,
    add_unique: Vec<&'a Unique>,
    drop_check: Vec<&'a Check>,
    add_check: Vec<&'a Check>,
    drop_index: Vec<&'a Index>,
    add_index: Vec<&'a Index>,
}

/// Items to drop (old side) and to add (new side) for one kind of named table item. `force` rebuilds an item that
/// did not change itself.
fn split<'a, T: PartialEq>(
    old: &[&'a T],
    new: &[&'a T],
    name: impl Fn(&T) -> &str,
    force: impl Fn(&T) -> bool,
) -> (Vec<&'a T>, Vec<&'a T>) {
    let mut drops = Vec::new();
    let mut adds = Vec::new();
    for o in old {
        match new.iter().find(|n| name(n) == name(o)) {
            None => drops.push(*o),
            Some(n) if n != o || force(n) => drops.push(*o),
            Some(_) => {}
        }
    }
    for n in new {
        match old.iter().find(|o| name(o) == name(n)) {
            None => adds.push(*n),
            Some(o) if n != o || force(n) => adds.push(*n),
            Some(_) => {}
        }
    }
    (drops, adds)
}

fn has_expression(i: &Index) -> bool {
    i.where_clause.is_some()
        || i.columns
            .iter()
            .any(|c| matches!(c.key, IndexKey::Expression(_)))
}

/// Returns the tables whose columns change type or disappear, plus the enums that were recreated (raw objects that
/// depend on them are recreated too).
#[allow(
    clippy::too_many_lines,
    reason = "one pass per phase, kept together so the ordering reads top to bottom"
)]
fn diff_tables(
    old: &Model,
    new: &Model,
    recreated: &BTreeSet<ObjectName>,
    forced: &Forced,
    out: &mut Out,
) -> BTreeSet<ObjectName> {
    let mut affected = BTreeSet::new();
    let mut type_changed: BTreeSet<(&ObjectName, &str)> = BTreeSet::new();
    let mut plans: Vec<TablePlan<'_>> = Vec::new();
    let dropped_tables: BTreeSet<&ObjectName> = old
        .tables
        .iter()
        .map(|t| &t.name)
        .filter(|n| new.find_table(n).is_none())
        .collect();

    // Pass 1: columns.
    for nt in &new.tables {
        let Some(ot) = old.find_table(&nt.name) else {
            out.create_tables.push(Change::CreateTable(nt.clone()));
            // `CREATE TABLE` would drop a redundant unique constraint; adding it keeps it, as in a migration.
            let inline = effective_uniques(nt);
            out.add_keys.extend(
                nt.uniques
                    .iter()
                    .filter(|u| !inline.iter().any(|i| std::ptr::eq(*i, *u)))
                    .map(|u| Change::AddUnique {
                        table: nt.name.clone(),
                        unique: u.clone(),
                    }),
            );
            out.rls
                .extend(nt.rls_enabled.then(|| Change::SetRowLevelSecurity {
                    table: nt.name.clone(),
                    enabled: true,
                }));
            out.create_indexes
                .extend(nt.indexes.iter().map(|i| Change::CreateIndex {
                    table: nt.name.clone(),
                    index: i.clone(),
                }));
            out.add_fks
                .extend(nt.foreign_keys.iter().map(|f| Change::AddForeignKey {
                    table: nt.name.clone(),
                    key: f.clone(),
                }));
            continue;
        };
        let mut plan = TablePlan {
            old: ot,
            new: nt,
            dropped: ot
                .columns
                .iter()
                .filter(|c| nt.find_column(&c.name).is_none())
                .collect(),
            added: nt
                .columns
                .iter()
                .filter(|c| ot.find_column(&c.name).is_none())
                .collect(),
            altered: Vec::new(),
            rebuild_all: false,
            rebuild_exprs: false,
        };
        if !plan.dropped.is_empty() {
            affected.insert(nt.name.clone());
        }
        for oc in &ot.columns {
            let Some(nc) = nt.find_column(&oc.name) else {
                continue;
            };
            let enum_recreated =
                matches!(element(&oc.ty), SqlType::Enum(n) if recreated.contains(n));
            let ty_changed = oc.ty != nc.ty || enum_recreated;
            // PostgreSQL cannot alter the type or the expression of a generated column.
            let recreate = nc.generated.is_some() && (oc.generated != nc.generated || ty_changed);
            let key = (nt.name.clone(), nc.name.clone());
            let redo_default = forced.defaults.contains(&key);
            if ty_changed || recreate {
                type_changed.insert((&nt.name, nc.name.as_str()));
                affected.insert(nt.name.clone());
            }
            plan.rebuild_all |= recreate;
            plan.rebuild_exprs |= enum_recreated;
            if ty_changed || recreate || redo_default || *oc != *nc {
                plan.altered.push(ColumnDelta {
                    old: oc,
                    new: nc,
                    ty_changed,
                    recreate,
                    redo_default,
                    expr_early: false,
                });
            }
        }
        // A generated column is derived data: when what it reads is dropped or changes type (or it calls a function
        // that is recreated), it is dropped first and added again afterwards.
        let changed_bases: Vec<&str> = plan
            .dropped
            .iter()
            .map(|c| c.name.as_str())
            .chain(
                plan.altered
                    .iter()
                    .filter(|d| d.ty_changed)
                    .map(|d| d.old.name.as_str()),
            )
            .collect();
        for oc in ot.columns.iter().filter(|c| c.generated.is_some()) {
            let (Some(nc), Some(expr)) = (nt.find_column(&oc.name), oc.generated.as_deref()) else {
                continue;
            };
            let by_function = nc.generated.is_some()
                && forced
                    .generated
                    .contains(&(nt.name.clone(), oc.name.clone()));
            if !(by_function || changed_bases.iter().any(|b| sqlnorm::mentions(expr, b))) {
                continue;
            }
            if nc.generated.is_none() {
                if let Some(d) = plan.altered.iter_mut().find(|d| d.old.name == oc.name) {
                    d.expr_early = true;
                }
                continue;
            }
            type_changed.insert((&nt.name, nc.name.as_str()));
            affected.insert(nt.name.clone());
            plan.rebuild_all = true;
            match plan.altered.iter_mut().find(|d| d.old.name == oc.name) {
                Some(d) => d.recreate = true,
                None => plan.altered.push(ColumnDelta {
                    old: oc,
                    new: nc,
                    ty_changed: false,
                    recreate: true,
                    redo_default: false,
                    expr_early: false,
                }),
            }
        }
        plans.push(plan);
    }

    // Pass 2: keys, checks and indexes; which tables lose a unique key (their foreign keys must be rebuilt).
    let mut unstable: BTreeSet<&ObjectName> = BTreeSet::new();
    let mut keys: Vec<Keys<'_>> = Vec::new();
    for p in &plans {
        let all = p.rebuild_all;
        let (drop_pk, add_pk) = split(
            &p.old.primary_key.iter().collect::<Vec<_>>(),
            &p.new.primary_key.iter().collect::<Vec<_>>(),
            |k| &k.name,
            |_| all,
        );
        let (drop_unique, add_unique) = split(
            &p.old.uniques.iter().collect::<Vec<_>>(),
            &p.new.uniques.iter().collect::<Vec<_>>(),
            |u| &u.name,
            |_| all,
        );
        let (drop_check, add_check) = split(
            &p.old.checks.iter().collect::<Vec<_>>(),
            &p.new.checks.iter().collect::<Vec<_>>(),
            |c| &c.name,
            |c| {
                all || p.rebuild_exprs
                    || forced
                        .checks
                        .contains(&(p.new.name.clone(), c.name.clone()))
            },
        );
        let (drop_index, add_index) = split(
            &p.old.indexes.iter().collect::<Vec<_>>(),
            &p.new.indexes.iter().collect::<Vec<_>>(),
            |i| &i.name,
            |i| {
                all || (p.rebuild_exprs && has_expression(i))
                    || forced
                        .indexes
                        .contains(&(p.new.name.clone(), i.name.clone()))
            },
        );
        if !drop_pk.is_empty() || !drop_unique.is_empty() || drop_index.iter().any(|i| i.unique) {
            unstable.insert(&p.new.name);
        }
        keys.push(Keys {
            drop_pk,
            add_pk,
            drop_unique,
            add_unique,
            drop_check,
            add_check,
            drop_index,
            add_index,
        });
    }

    // Pass 3: emit, table by table (sorted: the model is canonical).
    for (p, k) in plans.iter().zip(&keys) {
        let t = &p.new.name;
        let touched = |f: &ForeignKey| {
            p.rebuild_all
                || f.columns
                    .iter()
                    .any(|c| type_changed.contains(&(t, c.as_str())))
                || unstable.contains(&f.references)
                || f.referenced_columns
                    .iter()
                    .any(|c| type_changed.contains(&(&f.references, c.as_str())))
        };
        let (drop_fk, add_fk) = split(
            &p.old.foreign_keys.iter().collect::<Vec<_>>(),
            &p.new.foreign_keys.iter().collect::<Vec<_>>(),
            |f| &f.name,
            touched,
        );
        let drop_constraint = |name: &str| Change::DropConstraint {
            table: t.clone(),
            name: name.to_owned(),
        };
        out.drop_fks
            .extend(drop_fk.iter().map(|f| drop_constraint(&f.name)));
        out.drop_constraints
            .extend(k.drop_check.iter().map(|c| drop_constraint(&c.name)));
        out.drop_constraints
            .extend(k.drop_unique.iter().map(|u| drop_constraint(&u.name)));
        out.drop_constraints
            .extend(k.drop_pk.iter().map(|c| drop_constraint(&c.name)));
        out.drop_constraints
            .extend(k.drop_index.iter().map(|i| Change::DropIndex {
                table: t.clone(),
                name: i.name.clone(),
            }));

        out.drop_expressions
            .extend(
                p.altered
                    .iter()
                    .filter(|d| d.expr_early)
                    .map(|d| Change::DropExpression {
                        table: t.clone(),
                        column: d.old.name.clone(),
                    }),
            );
        let recreated_cols = p.altered.iter().filter(|d| d.recreate);
        // Generated columns first: they may read the other columns being dropped.
        let drop_column = |c: &Column| Change::DropColumn {
            table: t.clone(),
            column: c.name.clone(),
        };
        let doomed: Vec<&Column> = p
            .dropped
            .iter()
            .copied()
            .chain(recreated_cols.clone().map(|d| d.old))
            .collect();
        out.drop_columns.extend(
            doomed
                .iter()
                .filter(|c| c.generated.is_some())
                .map(|c| drop_column(c)),
        );
        out.drop_columns.extend(
            doomed
                .iter()
                .filter(|c| c.generated.is_none())
                .map(|c| drop_column(c)),
        );
        for d in p.altered.iter().filter(|d| !d.recreate) {
            alter_column(t, d, &mut out.alter_columns, &mut out.after_mid);
        }
        out.add_columns
            .extend(p.added.iter().map(|c| Change::AddColumn {
                table: t.clone(),
                column: (*c).clone(),
            }));
        out.add_columns
            .extend(recreated_cols.map(|d| Change::AddColumn {
                table: t.clone(),
                column: d.new.clone(),
            }));

        out.add_keys
            .extend(k.add_pk.iter().map(|x| Change::AddPrimaryKey {
                table: t.clone(),
                key: (*x).clone(),
            }));
        out.add_keys
            .extend(k.add_unique.iter().map(|x| Change::AddUnique {
                table: t.clone(),
                unique: (*x).clone(),
            }));
        out.add_keys
            .extend(k.add_check.iter().map(|x| Change::AddCheck {
                table: t.clone(),
                check: (*x).clone(),
            }));
        out.create_indexes
            .extend(k.add_index.iter().map(|x| Change::CreateIndex {
                table: t.clone(),
                index: (*x).clone(),
            }));
        out.add_fks
            .extend(add_fk.iter().map(|x| Change::AddForeignKey {
                table: t.clone(),
                key: (*x).clone(),
            }));
        if p.old.rls_enabled != p.new.rls_enabled {
            out.rls.push(Change::SetRowLevelSecurity {
                table: t.clone(),
                enabled: p.new.rls_enabled,
            });
        }
    }

    // Dropped tables: foreign keys between dropped tables go first so the order of the drops does not matter.
    for ot in old
        .tables
        .iter()
        .filter(|t| dropped_tables.contains(&t.name))
    {
        for f in ot
            .foreign_keys
            .iter()
            .filter(|f| f.references != ot.name && dropped_tables.contains(&f.references))
        {
            out.drop_fks.push(Change::DropConstraint {
                table: ot.name.clone(),
                name: f.name.clone(),
            });
        }
        out.drop_tables.push(Change::DropTable(ot.name.clone()));
    }
    affected
}

fn alter_column(
    table: &ObjectName,
    d: &ColumnDelta<'_>,
    out: &mut Vec<Change>,
    after_functions: &mut Vec<Change>,
) {
    let (before, after) = (d.old, d.new);
    let (tb, col) = (table.clone(), after.name.clone());
    let new_identity = after.identity.is_some() && before.identity.is_none();
    let drop_default = before.default.is_some()
        && (after.default.is_none() || d.ty_changed || new_identity || d.redo_default);
    if drop_default {
        out.push(Change::DropDefault {
            table: tb.clone(),
            column: col.clone(),
        });
    }
    if before.identity.is_some() && after.identity.is_none() {
        out.push(Change::DropIdentity {
            table: tb.clone(),
            column: col.clone(),
        });
    }
    if before.generated.is_some() && after.generated.is_none() && !d.expr_early {
        out.push(Change::DropExpression {
            table: tb.clone(),
            column: col.clone(),
        });
    }
    if d.ty_changed {
        out.push(Change::AlterColumnType {
            table: tb.clone(),
            column: col.clone(),
            from: before.ty.clone(),
            to: after.ty.clone(),
            using: using_needed(&before.ty, &after.ty) || before.ty == after.ty,
        });
    }
    if !before.not_null && after.not_null {
        out.push(Change::SetNotNull {
            table: tb.clone(),
            column: col.clone(),
        });
    }
    match (before.identity, after.identity) {
        (None, Some(kind)) => out.push(Change::AddIdentity {
            table: tb.clone(),
            column: col.clone(),
            kind,
        }),
        (Some(a), Some(b)) if a != b => out.push(Change::SetIdentity {
            table: tb.clone(),
            column: col.clone(),
            kind: b,
        }),
        _ => {}
    }
    if let Some(default) = &after.default
        && (before.default != after.default || drop_default || d.redo_default)
    {
        let out = if d.redo_default {
            after_functions
        } else {
            &mut *out
        };
        out.push(Change::SetDefault {
            table: tb.clone(),
            column: col.clone(),
            default: default.clone(),
        });
    }
    if before.not_null && !after.not_null {
        out.push(Change::DropNotNull {
            table: tb,
            column: col,
        });
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Raw objects

/// Dependencies first, ties by name. Only edges inside `items` count.
fn topo(items: Vec<&SqlObject>) -> Result<Vec<&SqlObject>, GenerateError> {
    let names: BTreeSet<&ObjectName> = items.iter().map(|o| &o.name).collect();
    let mut done: BTreeSet<&ObjectName> = BTreeSet::new();
    let mut left = items;
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let Some(pos) = left.iter().position(|o| {
            o.depends_on
                .iter()
                .all(|d| !names.contains(d) || done.contains(d) || *d == o.name)
        }) else {
            return Err(GenerateError::DependencyCycle(
                left.iter().map(|o| o.name.clone()).collect(),
            ));
        };
        let o = left.remove(pos);
        done.insert(&o.name);
        out.push(o);
    }
    Ok(out)
}

/// Objects that depend (directly or not) on a table: created after the tables and dropped before them. The others
/// (extensions, functions...) are created before the tables, so column defaults and checks can use them, and a
/// removed one is dropped after the tables.
fn late_objects(model: &Model) -> BTreeSet<&ObjectName> {
    let mut late: BTreeSet<&ObjectName> = BTreeSet::new();
    loop {
        let before = late.len();
        for o in &model.objects {
            if o.depends_on
                .iter()
                .any(|d| model.find_table(d).is_some() || late.contains(d))
            {
                late.insert(&o.name);
            }
        }
        if late.len() == before {
            return late;
        }
    }
}

/// Table items that use a raw object being recreated (matched by the object's name as a called function, quoting and
/// schema aware): they are dropped before the object and added again after it.
#[derive(Default)]
struct Forced {
    checks: BTreeSet<(ObjectName, String)>,
    indexes: BTreeSet<(ObjectName, String)>,
    /// Generated columns whose expression calls it (kept generated in the new model).
    generated: BTreeSet<(ObjectName, String)>,
    /// Columns whose default (old or new) calls it.
    defaults: BTreeSet<(ObjectName, String)>,
    /// Objects dropped and created in the middle (after the columns were altered) instead of at the ends.
    mid: BTreeSet<ObjectName>,
}

fn default_text(d: Option<&DefaultValue>) -> Option<&str> {
    match d {
        Some(DefaultValue::Sql(s)) => Some(s),
        _ => None,
    }
}

fn forced_dependents(old: &Model, new: &Model, recreate: &BTreeSet<ObjectName>) -> Forced {
    let mut f = Forced::default();
    for r in recreate {
        let uses = |sql: &str| sqlnorm::calls(sql, &r.schema, &r.name);
        let mut any = false;
        for nt in &new.tables {
            let Some(ot) = old.find_table(&nt.name) else {
                continue;
            };
            let key = |n: &str| (ot.name.clone(), n.to_owned());
            for c in ot.checks.iter().filter(|c| uses(&c.expression)) {
                any |= f.checks.insert(key(&c.name));
            }
            for i in &ot.indexes {
                let hit = i.where_clause.as_deref().is_some_and(uses)
                    || i.columns
                        .iter()
                        .any(|c| matches!(&c.key, IndexKey::Expression(e) if uses(e)));
                if hit {
                    any |= f.indexes.insert(key(&i.name));
                }
            }
            for oc in &ot.columns {
                let Some(nc) = nt.find_column(&oc.name) else {
                    continue;
                };
                if oc.generated.as_deref().is_some_and(uses) && nc.generated.is_some() {
                    any |= f.generated.insert(key(&oc.name));
                }
                let (od, nd) = (
                    default_text(oc.default.as_ref()),
                    default_text(nc.default.as_ref()),
                );
                if od.is_some_and(uses) || nd.is_some_and(uses) {
                    any |= f.defaults.insert(key(&oc.name));
                }
            }
        }
        if any {
            f.mid.insert(r.clone());
        }
    }
    // An early object that needs one of those must be created after it, so it moves to the middle as well.
    let late = late_objects(new);
    loop {
        let before = f.mid.len();
        for o in &new.objects {
            if recreate.contains(&o.name)
                && !late.contains(&o.name)
                && o.depends_on.iter().any(|d| f.mid.contains(d))
            {
                f.mid.insert(o.name.clone());
            }
        }
        if f.mid.len() == before {
            return f;
        }
    }
}

/// The raw objects to drop and create again: changed ones, and those that depend on something rebuilt.
fn recreated_objects(
    old: &Model,
    new: &Model,
    recreated_enums: &BTreeSet<ObjectName>,
    affected_tables: &BTreeSet<ObjectName>,
) -> Result<BTreeSet<ObjectName>, GenerateError> {
    let find_old = |n: &ObjectName| old.objects.iter().find(|o| o.name == *n);
    let mut recreate: BTreeSet<ObjectName> = BTreeSet::new();
    for no in &new.objects {
        let Some(oo) = find_old(&no.name) else {
            continue;
        };
        if oo.create != no.create || oo.kind != no.kind || oo.drop != no.drop {
            if oo.drop.is_none() {
                return Err(GenerateError::MissingDropSql(oo.name.clone()));
            }
            recreate.insert(no.name.clone());
        }
    }
    // What relies on a rebuilt enum or table is rebuilt too when it can be dropped; otherwise PostgreSQL refuses the
    // `DROP`/`ALTER` when the migration runs (never a silent loss).
    for no in &new.objects {
        if find_old(&no.name).is_some_and(|o| o.drop.is_some())
            && no
                .depends_on
                .iter()
                .any(|d| recreated_enums.contains(d) || affected_tables.contains(d))
        {
            recreate.insert(no.name.clone());
        }
    }
    // What relies on a recreated object must be recreated: without `drop` SQL that is an error.
    loop {
        let before = recreate.len();
        for no in &new.objects {
            if find_old(&no.name).is_some() && no.depends_on.iter().any(|d| recreate.contains(d)) {
                if find_old(&no.name).is_some_and(|o| o.drop.is_none()) {
                    return Err(GenerateError::MissingDropSql(no.name.clone()));
                }
                recreate.insert(no.name.clone());
            }
        }
        if recreate.len() == before {
            return Ok(recreate);
        }
    }
}

fn emit_objects(
    old: &Model,
    new: &Model,
    recreate: &BTreeSet<ObjectName>,
    mid: &BTreeSet<ObjectName>,
    out: &mut Out,
) -> Result<(), GenerateError> {
    let find_old = |n: &ObjectName| old.objects.iter().find(|o| o.name == *n);
    let removed: Vec<&SqlObject> = old
        .objects
        .iter()
        .filter(|o| !new.objects.iter().any(|n| n.name == o.name))
        .collect();
    if let Some(o) = removed.iter().find(|o| o.drop.is_none()) {
        return Err(GenerateError::MissingDropSql(o.name.clone()));
    }
    let old_late = late_objects(old);
    let (mut late_drop, early_drop): (Vec<&SqlObject>, Vec<&SqlObject>) = removed
        .into_iter()
        .partition(|o| old_late.contains(&o.name));
    let (mid_drop, recreated): (Vec<&SqlObject>, Vec<&SqlObject>) = old
        .objects
        .iter()
        .filter(|o| recreate.contains(&o.name))
        .partition(|o| mid.contains(&o.name));
    late_drop.extend(recreated);
    for (list, target) in [
        (late_drop, &mut out.drop_objects),
        (early_drop, &mut out.drop_objects_late),
        (mid_drop, &mut out.mid_drop),
    ] {
        let mut list = list;
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let mut drops = topo(list)?;
        drops.reverse();
        target.extend(drops.into_iter().map(|o| Change::DropObject(o.clone())));
    }

    let to_create: Vec<&SqlObject> = new
        .objects
        .iter()
        .filter(|o| find_old(&o.name).is_none() || recreate.contains(&o.name))
        .collect();
    let late = late_objects(new);
    for o in topo(to_create)? {
        let target = if mid.contains(&o.name) {
            &mut out.mid_create
        } else if late.contains(&o.name) {
            &mut out.objects_late
        } else {
            &mut out.objects_early
        };
        target.push(Change::CreateObject(o.clone()));
    }
    Ok(())
}

/// A dropped table, sequence, enum or index whose name another object of the migration takes (a table replaced by an
/// enum of the same name, an index name of a dropped table reused...): the drop moves before the rename/create when
/// nothing depends on keeping the object, otherwise the migration must be split.
#[allow(
    clippy::too_many_lines,
    reason = "claims, conflicts and the move, in that order"
)]
fn reorder_reused_names(old: &Model, new: &Model, out: &mut Out) -> Result<(), GenerateError> {
    type Name = (String, String);
    let key = |n: &ObjectName| -> Name { (n.schema.clone(), n.name.clone()) };
    let in_schema = |t: &ObjectName, n: &str| -> Name { (t.schema.clone(), n.to_owned()) };
    let mut rel: BTreeSet<Name> = BTreeSet::new(); // tables, sequences, indexes, key indexes
    let mut types: BTreeSet<Name> = BTreeSet::new(); // enums and the row types of tables
    let mut by_rename: BTreeSet<Name> = BTreeSet::new(); // the part of `rel` taken by renames (before the drops)
    for c in out
        .create_tables
        .iter()
        .chain(&out.enums)
        .chain(&out.sequences)
        .chain(&out.renames)
        .chain(&out.renames2)
        .chain(&out.create_indexes)
        .chain(&out.add_keys)
    {
        match c {
            Change::CreateTable(t) => {
                rel.insert(key(&t.name));
                types.insert(key(&t.name));
                rel.extend(t.primary_key.iter().map(|k| in_schema(&t.name, &k.name)));
                rel.extend(t.uniques.iter().map(|u| in_schema(&t.name, &u.name)));
            }
            Change::CreateSequence(s) => {
                rel.insert(key(&s.name));
            }
            Change::CreateEnum(e) => {
                types.insert(key(&e.name));
            }
            Change::RenameTable { to, .. } => {
                rel.insert(key(to));
                types.insert(key(to));
                by_rename.insert(key(to));
            }
            Change::RenameSequence { to, .. } => {
                rel.insert(key(to));
                by_rename.insert(key(to));
            }
            Change::RenameEnum { to, .. } => {
                types.insert(key(to));
            }
            Change::RenameIndex { table, to, .. } => {
                rel.insert(in_schema(table, to));
                by_rename.insert(in_schema(table, to));
            }
            Change::RenameConstraint { table, to, .. } => {
                let key_name = new.find_table(table).is_some_and(|t| {
                    t.primary_key.iter().any(|k| k.name == *to)
                        || t.uniques.iter().any(|u| u.name == *to)
                });
                if key_name {
                    rel.insert(in_schema(table, to));
                    by_rename.insert(in_schema(table, to));
                }
            }
            Change::CreateIndex { table, index } => {
                rel.insert(in_schema(table, &index.name));
            }
            Change::AddPrimaryKey { table, key } => {
                rel.insert(in_schema(table, &key.name));
            }
            Change::AddUnique { table, unique } => {
                rel.insert(in_schema(table, &unique.name));
            }
            _ => {}
        }
    }
    let conflict = |what: String| {
        GenerateError::RenameConflict(vec![format!(
            "{what}: its name is taken by another object of the same migration and other objects depend on it; split the change into two migrations"
        )])
    };

    // Which dropped objects move.
    let mut moved_tables: Vec<ObjectName> = Vec::new();
    for c in &out.drop_tables {
        let Change::DropTable(n) = c else { continue };
        let own_indexes = old.find_table(n).into_iter().flat_map(|t| {
            t.indexes
                .iter()
                .map(|i| i.name.clone())
                .chain(t.primary_key.iter().map(|k| k.name.clone()))
                .chain(t.uniques.iter().map(|u| u.name.clone()))
        });
        let hit = rel.contains(&key(n))
            || types.contains(&key(n))
            || own_indexes
                .into_iter()
                .any(|i| rel.contains(&in_schema(n, &i)));
        if hit {
            moved_tables.push(n.clone());
        }
    }
    let moved_sequences: Vec<ObjectName> = out
        .drop_sequences
        .iter()
        .filter_map(|c| match c {
            Change::DropSequence(n) if rel.contains(&key(n)) => Some(n.clone()),
            _ => None,
        })
        .collect();
    let moved_enums: Vec<ObjectName> = out
        .drop_enums
        .iter()
        .filter_map(|c| match c {
            Change::DropEnum(n) if types.contains(&key(n)) => Some(n.clone()),
            _ => None,
        })
        .collect();
    let mut moved_indexes: Vec<Change> = Vec::new();
    // A rebuilt index that was renamed is dropped under its new name: that drop is not a clash.
    let renamed_here = |table: &ObjectName, name: &str, index: bool| {
        out.renames2.iter().any(|c| match c {
            Change::RenameIndex { table: t, to, .. } => index && t == table && to == name,
            Change::RenameConstraint { table: t, to, .. } => !index && t == table && to == name,
            _ => false,
        })
    };
    for c in &out.drop_constraints {
        match c {
            Change::DropIndex { table, name }
                if by_rename.contains(&in_schema(table, name))
                    && !renamed_here(table, name, true) =>
            {
                let unique = old
                    .find_table(table)
                    .and_then(|t| t.indexes.iter().find(|i| i.name == *name))
                    .is_some_and(|i| i.unique);
                if unique {
                    return Err(conflict(format!("index {}.{name}", table.schema)));
                }
                moved_indexes.push(c.clone());
            }
            Change::DropConstraint { table, name }
                if by_rename.contains(&in_schema(table, name))
                    && !renamed_here(table, name, false) =>
            {
                let key_name = old.find_table(table).is_some_and(|t| {
                    t.primary_key.iter().any(|k| k.name == *name)
                        || t.uniques.iter().any(|u| u.name == *name)
                });
                if key_name {
                    return Err(conflict(format!("constraint {name} of {table}")));
                }
            }
            _ => {}
        }
    }
    if moved_tables.is_empty()
        && moved_sequences.is_empty()
        && moved_enums.is_empty()
        && moved_indexes.is_empty()
    {
        return Ok(());
    }

    // Nothing that survives may depend on a moved sequence or enum.
    let survives = |t: &ObjectName| !moved_tables.contains(t);
    for s in &moved_sequences {
        let used = old.tables.iter().filter(|t| survives(&t.name)).any(|t| {
            t.columns
                .iter()
                .any(|c| matches!(&c.default, Some(DefaultValue::Sql(d)) if d.contains(&s.name)))
        });
        if used {
            return Err(conflict(format!("sequence {s}")));
        }
    }
    for e in &moved_enums {
        let used = old.tables.iter().filter(|t| survives(&t.name)).any(|t| {
            t.columns
                .iter()
                .any(|c| matches!(element(&c.ty), SqlType::Enum(n) if n == e))
        });
        if used {
            return Err(conflict(format!("enum {e}")));
        }
    }

    // Foreign keys that point at a moved table go first.
    let mut fks: Vec<Change> = Vec::new();
    for t in &old.tables {
        for f in t
            .foreign_keys
            .iter()
            .filter(|f| moved_tables.contains(&f.references) && f.references != t.name)
        {
            let drop = Change::DropConstraint {
                table: t.name.clone(),
                name: f.name.clone(),
            };
            if !moved_tables.contains(&t.name) || !fks.contains(&drop) {
                fks.push(drop);
            }
        }
    }
    let moved: Vec<Change> = moved_tables
        .iter()
        .map(|n| Change::DropTable(n.clone()))
        .chain(
            moved_sequences
                .iter()
                .map(|n| Change::DropSequence(n.clone())),
        )
        .chain(moved_enums.iter().map(|n| Change::DropEnum(n.clone())))
        .collect();
    out.drop_fks.retain(|c| !fks.contains(c));
    out.drop_tables.retain(|c| !moved.contains(c));
    out.drop_sequences.retain(|c| !moved.contains(c));
    out.drop_enums.retain(|c| !moved.contains(c));
    out.drop_constraints.retain(|c| !moved_indexes.contains(c));
    out.early_drops.extend(fks);
    out.early_drops.extend(moved);
    out.early_drops.extend(moved_indexes);
    Ok(())
}

/// A label added with `ADD VALUE` cannot be used before the transaction commits, and a migration is one transaction:
/// refuse a migration that adds a label and also uses it (a default, check, index predicate or raw object that
/// mentions the quoted label). Only changes of this migration are looked at; what already exists cannot use it.
fn check_enum_labels(new: &Model, changes: &[Change]) -> Result<(), GenerateError> {
    for added in changes {
        let Change::AddEnumValue { name, value, .. } = added else {
            continue;
        };
        let literal = format!("'{}'", value.replace('\'', "''"));
        let is_enum = |ty: &SqlType| matches!(element(ty), SqlType::Enum(n) if n == name);
        let enum_table = |t: &ObjectName| {
            new.find_table(t)
                .is_some_and(|t| t.columns.iter().any(|c| is_enum(&c.ty)))
        };
        let default_uses = |c: &Column| {
            is_enum(&c.ty)
                && match &c.default {
                    Some(DefaultValue::Sql(s)) => s.contains(&literal),
                    Some(DefaultValue::Literal(Literal::Text(t))) => t == value,
                    _ => false,
                }
        };
        for change in changes {
            let used_by = match change {
                Change::CreateTable(t) => t
                    .columns
                    .iter()
                    .find(|c| default_uses(c))
                    .map(|c| format!("the default of {}.{}", t.name, c.name))
                    .or_else(|| {
                        let has_enum = t.columns.iter().any(|c| is_enum(&c.ty));
                        t.checks
                            .iter()
                            .find(|c| has_enum && c.expression.contains(&literal))
                            .map(|c| format!("check {}", c.name))
                    }),
                Change::AddColumn { table, column } => {
                    default_uses(column).then(|| format!("the default of {table}.{}", column.name))
                }
                Change::SetDefault {
                    table,
                    column,
                    default,
                } => new
                    .find_table(table)
                    .and_then(|t| t.find_column(column))
                    .filter(|c| {
                        is_enum(&c.ty)
                            && matches!(default, DefaultValue::Sql(s) if s.contains(&literal))
                    })
                    .map(|_| format!("the default of {table}.{column}")),
                Change::AddCheck { table, check } => (enum_table(table)
                    && check.expression.contains(&literal))
                .then(|| format!("check {} on {table}", check.name)),
                Change::CreateIndex { table, index } => (enum_table(table)
                    && (index
                        .where_clause
                        .as_deref()
                        .is_some_and(|w| w.contains(&literal))
                        || index.columns.iter().any(
                            |c| matches!(&c.key, IndexKey::Expression(e) if e.contains(&literal)),
                        )))
                .then(|| format!("index {} on {table}", index.name)),
                Change::CreateObject(o) => (o.depends_on.contains(name)
                    && o.create.contains(&literal))
                .then(|| format!("raw object {}", o.name)),
                _ => None,
            };
            if let Some(used_by) = used_by {
                return Err(GenerateError::EnumValueUsed {
                    name: name.clone(),
                    value: value.clone(),
                    used_by,
                });
            }
        }
    }
    Ok(())
}
