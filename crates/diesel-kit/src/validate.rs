//! Whole-model validation: everything that needs more than one item to be checked.

use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::model::{
    Column, DefaultValue, Enum, ForeignKey, Index, IndexKey, Model, ObjectName, SqlObject, SqlType,
    Table,
};

/// PostgreSQL truncates identifiers longer than this many bytes.
const MAX_IDENTIFIER_BYTES: usize = 63;

/// What kind of problem a [`ValidationError`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValidationErrorKind {
    /// An object lives in a schema that was not declared.
    UndeclaredSchema,
    /// Two objects (or columns, labels...) share a name that must be unique.
    DuplicateName,
    /// A name is empty or longer than PostgreSQL allows.
    InvalidName,
    /// A key, index or foreign key names a column that does not exist.
    UnknownColumn,
    /// A foreign key points at a table that does not exist.
    UnknownTable,
    /// A column uses an enum that was not declared.
    UnknownEnum,
    /// A raw-SQL object depends on something that does not exist.
    UnknownDependency,
    /// A list that must not be empty is empty (enum without labels, key without columns, empty SQL...).
    Empty,
    /// A type parameter is out of range.
    InvalidType,
    /// Column options that cannot be combined (default + generated, identity on a text column...).
    ConflictingColumnOptions,
    /// A primary key column is nullable.
    NullablePrimaryKey,
    /// A foreign key does not match the referenced columns in number, or they are not unique.
    InvalidForeignKey,
    /// `renamed_from` points at the current name or at a name another item uses.
    InvalidRename,
    /// Raw-SQL objects depend on each other in a loop.
    DependencyCycle,
}

/// One problem found by [`Model::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ValidationError {
    /// What kind of problem it is, for matching.
    pub kind: ValidationErrorKind,
    /// Where it is, such as `table public.invoices, column total`.
    pub location: String,
    /// What is wrong, in a sentence.
    pub message: String,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.location, self.message)
    }
}

impl std::error::Error for ValidationError {}

impl Model {
    /// Checks everything that needs the whole model and returns **all** problems, not just the first.
    ///
    /// # Errors
    ///
    /// Returns every [`ValidationError`] found; the list is never empty.
    pub fn validate(&self) -> Result<(), Vec<ValidationError>> {
        let mut v = Validator {
            model: self,
            errors: Vec::new(),
        };
        v.run();
        if v.errors.is_empty() {
            Ok(())
        } else {
            Err(v.errors)
        }
    }
}

struct Validator<'a> {
    model: &'a Model,
    errors: Vec<ValidationError>,
}

impl Validator<'_> {
    fn err(&mut self, kind: ValidationErrorKind, location: &str, message: impl Into<String>) {
        self.errors.push(ValidationError {
            kind,
            location: location.to_owned(),
            message: message.into(),
        });
    }

    fn run(&mut self) {
        self.schemas_and_names();
        for e in &self.model.enums {
            self.enum_(e);
        }
        for t in &self.model.tables {
            self.table(t);
        }
        for o in &self.model.objects {
            self.object(o);
        }
        self.object_cycles();
    }

    fn identifier(&mut self, location: &str, what: &str, name: &str) {
        if name.is_empty() {
            self.err(
                ValidationErrorKind::InvalidName,
                location,
                format!("{what} name is empty"),
            );
        } else if name.len() > MAX_IDENTIFIER_BYTES {
            self.err(
                ValidationErrorKind::InvalidName,
                location,
                format!("{what} name `{name}` is {} bytes; PostgreSQL truncates names over {MAX_IDENTIFIER_BYTES}", name.len()),
            );
        }
    }

    fn schema_declared(&mut self, location: &str, name: &ObjectName) {
        self.identifier(location, "object", &name.name);
        if name.schema != ObjectName::PUBLIC && !self.model.schemas.contains(&name.schema) {
            self.err(
                ValidationErrorKind::UndeclaredSchema,
                location,
                format!(
                    "schema `{}` is not declared (add it to the model)",
                    name.schema
                ),
            );
        }
    }

    /// Declared schemas, and names that share PostgreSQL's relation/type namespace within a schema.
    fn schemas_and_names(&mut self) {
        let mut seen_schemas = HashSet::new();
        for s in &self.model.schemas {
            self.identifier(&format!("schema {s}"), "schema", s);
            if !seen_schemas.insert(s.as_str()) {
                self.err(
                    ValidationErrorKind::DuplicateName,
                    &format!("schema {s}"),
                    "declared twice",
                );
            }
        }
        // (schema, name) -> what owns it. Tables, enums, sequences, indexes and the indexes behind primary keys and
        // unique constraints all live in one namespace.
        let mut taken: HashMap<(String, String), String> = HashMap::new();
        let mut claim = |this: &mut Self, schema: &str, name: &str, owner: String| {
            let key = (schema.to_owned(), name.to_owned());
            if let Some(first) = taken.get(&key) {
                let message = format!("`{schema}.{name}` is already used by {first}");
                this.err(ValidationErrorKind::DuplicateName, &owner, message);
            } else {
                taken.insert(key, owner);
            }
        };
        for e in &self.model.enums {
            claim(
                self,
                &e.name.schema,
                &e.name.name,
                format!("enum {}", e.name),
            );
        }
        for s in &self.model.sequences {
            let loc = format!("sequence {}", s.name);
            self.schema_declared(&loc, &s.name);
            claim(self, &s.name.schema, &s.name.name, loc);
        }
        for t in &self.model.tables {
            let schema = &t.name.schema;
            claim(self, schema, &t.name.name, format!("table {}", t.name));
            let named = t
                .primary_key
                .iter()
                .map(|k| (&k.name, "primary key"))
                .chain(t.uniques.iter().map(|u| (&u.name, "unique constraint")))
                .chain(t.indexes.iter().map(|i| (&i.name, "index")));
            for (name, what) in named {
                claim(
                    self,
                    schema,
                    name,
                    format!("{what} `{name}` of table {}", t.name),
                );
            }
        }
        let mut objects = HashSet::new();
        for o in &self.model.objects {
            if !objects.insert(&o.name) {
                self.err(
                    ValidationErrorKind::DuplicateName,
                    &format!("object {}", o.name),
                    "declared twice",
                );
            }
        }
    }

    fn enum_(&mut self, e: &Enum) {
        let loc = format!("enum {}", e.name);
        self.schema_declared(&loc, &e.name);
        if e.values.is_empty() {
            self.err(
                ValidationErrorKind::Empty,
                &loc,
                "an enum needs at least one value",
            );
        }
        let mut seen = HashSet::new();
        for v in &e.values {
            if !seen.insert(v) {
                self.err(
                    ValidationErrorKind::DuplicateName,
                    &loc,
                    format!("value `{v}` appears twice"),
                );
            }
        }
        if e.renamed_from.as_deref() == Some(e.name.name.as_str()) {
            self.err(
                ValidationErrorKind::InvalidRename,
                &loc,
                "`renamed_from` is the current name",
            );
        }
    }

    fn table(&mut self, t: &Table) {
        let loc = format!("table {}", t.name);
        self.schema_declared(&loc, &t.name);
        if t.columns.is_empty() {
            self.err(
                ValidationErrorKind::Empty,
                &loc,
                "a table needs at least one column",
            );
        }
        if t.renamed_from.as_deref() == Some(t.name.name.as_str()) {
            self.err(
                ValidationErrorKind::InvalidRename,
                &loc,
                "`renamed_from` is the current name",
            );
        }
        self.columns(t, &loc);
        self.keys(t, &loc);
        for i in &t.indexes {
            self.index(t, i, &loc);
        }
        let mut check_names = HashSet::new();
        for c in &t.checks {
            let cloc = format!("{loc}, check {}", c.name);
            self.identifier(&cloc, "check", &c.name);
            if !check_names.insert(&c.name) {
                self.err(ValidationErrorKind::DuplicateName, &cloc, "declared twice");
            }
            if c.expression.trim().is_empty() {
                self.err(
                    ValidationErrorKind::Empty,
                    &cloc,
                    "the check expression is empty",
                );
            }
        }
        let mut fk_names = HashSet::new();
        for fk in &t.foreign_keys {
            let floc = format!("{loc}, foreign key {}", fk.name);
            self.identifier(&floc, "foreign key", &fk.name);
            if !fk_names.insert(&fk.name) {
                self.err(ValidationErrorKind::DuplicateName, &floc, "declared twice");
            }
            self.foreign_key(t, fk, &floc);
        }
    }

    fn columns(&mut self, t: &Table, loc: &str) {
        let mut names = HashSet::new();
        let mut old_names = HashSet::new();
        for c in &t.columns {
            let cloc = format!("{loc}, column {}", c.name);
            self.identifier(&cloc, "column", &c.name);
            if !names.insert(&c.name) {
                self.err(ValidationErrorKind::DuplicateName, &cloc, "declared twice");
            }
            if let Some(old) = &c.renamed_from {
                if old == &c.name || t.find_column(old).is_some() {
                    self.err(
                        ValidationErrorKind::InvalidRename,
                        &cloc,
                        format!(
                            "`renamed_from = \"{old}\"` is still the name of a column in this table"
                        ),
                    );
                }
                if !old_names.insert(old) {
                    self.err(
                        ValidationErrorKind::InvalidRename,
                        &cloc,
                        format!("`{old}` is renamed twice"),
                    );
                }
            }
            self.column(c, &cloc);
        }
    }

    fn column(&mut self, c: &Column, loc: &str) {
        self.sql_type(&c.ty, loc);
        let options = [
            c.default.is_some(),
            c.generated.is_some(),
            c.identity.is_some(),
        ];
        if options.iter().filter(|o| **o).count() > 1 {
            self.err(
                ValidationErrorKind::ConflictingColumnOptions,
                loc,
                "a column can have only one of `default`, `generated` and `identity`",
            );
        }
        if c.identity.is_some()
            && !matches!(c.ty, SqlType::SmallInt | SqlType::Integer | SqlType::BigInt)
        {
            self.err(
                ValidationErrorKind::ConflictingColumnOptions,
                loc,
                format!(
                    "identity columns must be smallint, integer or bigint, not {}",
                    c.ty
                ),
            );
        }
        if matches!(&c.default, Some(DefaultValue::Sql(s)) if s.trim().is_empty())
            || c.generated.as_ref().is_some_and(|s| s.trim().is_empty())
        {
            self.err(
                ValidationErrorKind::Empty,
                loc,
                "the default or generated expression is empty",
            );
        }
    }

    fn sql_type(&mut self, ty: &SqlType, loc: &str) {
        let bad = |this: &mut Self, message: String| {
            this.err(ValidationErrorKind::InvalidType, loc, message);
        };
        match ty {
            SqlType::Numeric { precision, scale } => {
                if matches!(precision, Some(p) if !(1..=1000).contains(p)) {
                    bad(self, "numeric precision must be between 1 and 1000".into());
                } else if let (Some(p), Some(s)) = (precision, scale) {
                    if s > p {
                        bad(
                            self,
                            format!("numeric scale ({s}) cannot exceed precision ({p})"),
                        );
                    }
                } else if scale.is_some() {
                    bad(self, "numeric scale needs a precision".into());
                }
            }
            SqlType::Varchar(Some(n)) | SqlType::Char(Some(n)) if !(1..=10_485_760).contains(n) => {
                bad(
                    self,
                    "character length must be between 1 and 10485760".into(),
                );
            }
            SqlType::Time {
                precision: Some(p), ..
            }
            | SqlType::Timestamp {
                precision: Some(p), ..
            }
            | SqlType::Interval { precision: Some(p) }
                if *p > 6 =>
            {
                bad(self, "time precision must be between 0 and 6".into());
            }
            SqlType::Custom(sql) if sql.trim().is_empty() => {
                bad(self, "custom type is empty".into());
            }
            SqlType::Enum(name) => {
                if self.model.find_enum(name).is_none() {
                    self.err(
                        ValidationErrorKind::UnknownEnum,
                        loc,
                        format!("enum `{name}` is not declared in the model"),
                    );
                }
            }
            SqlType::Array(inner) => self.sql_type(inner, loc),
            _ => {}
        }
    }

    /// Checks that `columns` is non-empty, has no repeats and exists in `t`.
    fn column_list(&mut self, t: &Table, columns: &[String], loc: &str) {
        if columns.is_empty() {
            self.err(ValidationErrorKind::Empty, loc, "no columns given");
        }
        let mut seen = HashSet::new();
        for c in columns {
            if t.find_column(c).is_none() {
                self.err(
                    ValidationErrorKind::UnknownColumn,
                    loc,
                    format!("column `{c}` does not exist in table {}", t.name),
                );
            } else if !seen.insert(c) {
                self.err(
                    ValidationErrorKind::DuplicateName,
                    loc,
                    format!("column `{c}` is listed twice"),
                );
            }
        }
    }

    fn keys(&mut self, t: &Table, loc: &str) {
        if let Some(pk) = &t.primary_key {
            let kloc = format!("{loc}, primary key {}", pk.name);
            self.identifier(&kloc, "primary key", &pk.name);
            self.column_list(t, &pk.columns, &kloc);
            for c in pk
                .columns
                .iter()
                .filter_map(|n| t.find_column(n))
                .filter(|c| !c.not_null)
            {
                self.err(
                    ValidationErrorKind::NullablePrimaryKey,
                    &kloc,
                    format!(
                        "column `{}` is part of the primary key and must be `not_null`",
                        c.name
                    ),
                );
            }
        }
        for u in &t.uniques {
            let kloc = format!("{loc}, unique {}", u.name);
            self.identifier(&kloc, "unique constraint", &u.name);
            self.column_list(t, &u.columns, &kloc);
        }
    }

    fn index(&mut self, t: &Table, i: &Index, loc: &str) {
        let at = format!("{loc}, index {}", i.name);
        self.identifier(&at, "index", &i.name);
        if i.columns.is_empty() {
            self.err(
                ValidationErrorKind::Empty,
                &at,
                "an index needs at least one column or expression",
            );
        }
        for key in i.columns.iter().map(|c| &c.key) {
            match key {
                IndexKey::Column(c) if t.find_column(c).is_none() => self.err(
                    ValidationErrorKind::UnknownColumn,
                    &at,
                    format!("column `{c}` does not exist in table {}", t.name),
                ),
                IndexKey::Expression(e) if e.trim().is_empty() => {
                    self.err(
                        ValidationErrorKind::Empty,
                        &at,
                        "the index expression is empty",
                    );
                }
                _ => {}
            }
        }
        for c in i.include.iter().filter(|c| t.find_column(c).is_none()) {
            self.err(
                ValidationErrorKind::UnknownColumn,
                &at,
                format!("`include` column `{c}` does not exist in table {}", t.name),
            );
        }
        if i.where_clause.as_ref().is_some_and(|w| w.trim().is_empty()) {
            self.err(
                ValidationErrorKind::Empty,
                &at,
                "the `WHERE` predicate is empty",
            );
        }
    }

    fn foreign_key(&mut self, t: &Table, fk: &ForeignKey, loc: &str) {
        self.column_list(t, &fk.columns, loc);
        let Some(target) = self.model.find_table(&fk.references) else {
            self.err(
                ValidationErrorKind::UnknownTable,
                loc,
                format!("references table `{}`, which does not exist", fk.references),
            );
            return;
        };
        let mut known = true;
        for c in &fk.referenced_columns {
            if target.find_column(c).is_none() {
                known = false;
                self.err(
                    ValidationErrorKind::UnknownColumn,
                    loc,
                    format!(
                        "references column `{c}`, which does not exist in table {}",
                        target.name
                    ),
                );
            }
        }
        if fk.columns.len() != fk.referenced_columns.len() {
            self.err(
                ValidationErrorKind::InvalidForeignKey,
                loc,
                format!(
                    "{} column(s) reference {} column(s); the counts must match",
                    fk.columns.len(),
                    fk.referenced_columns.len()
                ),
            );
        } else if known
            && !fk.referenced_columns.is_empty()
            && !is_unique_key(target, &fk.referenced_columns)
        {
            self.err(
                ValidationErrorKind::InvalidForeignKey,
                loc,
                format!(
                    "({}) is not the primary key or a unique constraint of {}, so PostgreSQL rejects the reference",
                    fk.referenced_columns.join(", "),
                    target.name
                ),
            );
        }
    }

    fn object(&mut self, o: &SqlObject) {
        let loc = format!("object {}", o.name);
        self.schema_declared(&loc, &o.name);
        if o.create.trim().is_empty() {
            self.err(ValidationErrorKind::Empty, &loc, "the create SQL is empty");
        }
        if o.drop.as_ref().is_some_and(|d| d.trim().is_empty()) {
            self.err(
                ValidationErrorKind::Empty,
                &loc,
                "the drop SQL is empty (omit it instead)",
            );
        }
        for d in &o.depends_on {
            let m = self.model;
            let exists = m.find_table(d).is_some()
                || m.find_enum(d).is_some()
                || m.sequences.iter().any(|s| &s.name == d)
                || m.objects.iter().any(|x| &x.name == d);
            if &o.name == d {
                self.err(
                    ValidationErrorKind::DependencyCycle,
                    &loc,
                    "depends on itself",
                );
            } else if !exists {
                self.err(
                    ValidationErrorKind::UnknownDependency,
                    &loc,
                    format!("depends on `{d}`, which is not a table, enum, sequence or object of the model"),
                );
            }
        }
    }

    /// Depth-first search over object-to-object dependencies.
    fn object_cycles(&mut self) {
        let deps: HashMap<&ObjectName, Vec<&ObjectName>> = self
            .model
            .objects
            .iter()
            .map(|o| {
                (
                    &o.name,
                    o.depends_on.iter().filter(|d| *d != &o.name).collect(),
                )
            })
            .collect();
        // 0 = unseen, 1 = on the current path, 2 = done
        let mut state: HashMap<&ObjectName, u8> = HashMap::new();
        let mut cycles = Vec::new();
        for start in self.model.objects.iter().map(|o| &o.name) {
            let mut stack = vec![(start, 0usize)];
            while let Some((node, next)) = stack.pop() {
                if next == 0 {
                    match state.get(node) {
                        Some(2) => continue,
                        Some(1) => {
                            cycles.push(node.to_string());
                            continue;
                        }
                        _ => {
                            state.insert(node, 1);
                        }
                    }
                }
                match deps.get(node).and_then(|d| d.get(next)) {
                    Some(dep) if deps.contains_key(*dep) => {
                        stack.push((node, next + 1));
                        stack.push((dep, 0));
                    }
                    Some(_) => stack.push((node, next + 1)),
                    None => {
                        state.insert(node, 2);
                    }
                }
            }
        }
        for name in cycles {
            self.err(
                ValidationErrorKind::DependencyCycle,
                &format!("object {name}"),
                "depends on itself through other objects",
            );
        }
    }
}

/// True when `columns` (as a set) is the primary key, a unique constraint or a plain unique index of `t`.
fn is_unique_key(t: &Table, columns: &[String]) -> bool {
    let wanted: HashSet<&String> = columns.iter().collect();
    let same =
        |cols: &[String]| cols.len() == wanted.len() && cols.iter().all(|c| wanted.contains(c));
    t.primary_key.as_ref().is_some_and(|k| same(&k.columns))
        || t.uniques.iter().any(|u| same(&u.columns))
        || t.indexes
            .iter()
            .filter(|i| i.unique && i.where_clause.is_none())
            .any(|i| {
                let cols: Option<Vec<String>> = i
                    .columns
                    .iter()
                    .map(|c| match &c.key {
                        IndexKey::Column(n) => Some(n.clone()),
                        IndexKey::Expression(_) => None,
                    })
                    .collect();
                cols.is_some_and(|c| same(&c))
            })
}
