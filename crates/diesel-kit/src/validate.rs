//! Whole-model validation: everything that needs more than one item to be checked.

use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::model::{
    Column, DefaultValue, Enum, ForeignKey, Index, IndexKey, Literal, Model, ObjectName, Sequence,
    SqlObject, SqlType, Table,
};
use crate::pgname::MAX_IDENTIFIER_BYTES;

/// PostgreSQL: tables can have at most 1600 columns.
const MAX_COLUMNS: usize = 1600;
/// PostgreSQL's `INDEX_MAX_KEYS`: columns of an index (key and `INCLUDE`), of a unique constraint or a foreign key.
const MAX_INDEX_COLUMNS: usize = 32;

/// What kind of problem a [`ValidationError`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValidationErrorKind {
    /// An object lives in a schema that was not declared.
    UndeclaredSchema,
    /// Two objects (or columns, labels...) share a name that must be unique.
    DuplicateName,
    /// A name is empty, longer than 63 bytes or contains a NUL byte; or `public` is declared as a schema.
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
    /// A sequence option PostgreSQL rejects (`INCREMENT 0`, `MINVALUE` above `MAXVALUE`, `START` out of range...).
    InvalidSequence,
    /// A literal default that PostgreSQL would reject for the column type (or an enum value that is not a label).
    InvalidDefault,
    /// A PostgreSQL limit is exceeded (1600 columns in a table, 32 columns in an index or key).
    LimitExceeded,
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
            tables: self.tables.iter().map(|t| (&t.name, t)).collect(),
            enums: self.enums.iter().map(|e| (&e.name, e)).collect(),
            known_names: (self.tables.iter().map(|t| &t.name))
                .chain(self.enums.iter().map(|e| &e.name))
                .chain(self.sequences.iter().map(|q| &q.name))
                .chain(self.objects.iter().map(|o| &o.name))
                .collect(),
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
    /// Lookups by name, built once so every check is linear in the size of the model.
    tables: HashMap<&'a ObjectName, &'a Table>,
    enums: HashMap<&'a ObjectName, &'a Enum>,
    /// Everything a raw object can depend on: tables, enums, sequences and other objects.
    known_names: HashSet<&'a ObjectName>,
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
        for q in &self.model.sequences {
            self.sequence(q);
        }
        self.renames();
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
        } else {
            self.identifier_bytes(location, what, name);
        }
    }

    /// The rules every PostgreSQL identifier (and enum label) follows: at most 63 bytes, no NUL byte.
    fn identifier_bytes(&mut self, location: &str, what: &str, name: &str) {
        if name.len() > MAX_IDENTIFIER_BYTES {
            self.err(
                ValidationErrorKind::InvalidName,
                location,
                format!(
                    "{what} `{name}` is {} bytes; PostgreSQL allows at most {MAX_IDENTIFIER_BYTES}",
                    name.len()
                ),
            );
        }
        if name.contains('\0') {
            self.err(
                ValidationErrorKind::InvalidName,
                location,
                format!("{what} `{}` contains a NUL byte", name.replace('\0', "\\0")),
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
            if s == ObjectName::PUBLIC {
                self.err(
                    ValidationErrorKind::InvalidName,
                    &format!("schema {s}"),
                    "`public` always exists and is not declared",
                );
            }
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
            self.identifier_bytes(&loc, "enum label", v);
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
        if t.columns.len() > MAX_COLUMNS {
            self.err(
                ValidationErrorKind::LimitExceeded,
                &loc,
                format!(
                    "{} columns; PostgreSQL tables can have at most {MAX_COLUMNS}",
                    t.columns.len()
                ),
            );
        }
        self.columns(t, &loc);
        self.keys(t, &loc);
        for i in &t.indexes {
            self.index(t, i, &loc);
        }
        // All constraints of a table share one namespace. Primary keys and unique constraints are already compared
        // with each other (and with indexes and tables) as relations; here checks and foreign keys join them.
        let mut constraints: HashMap<&str, &'static str> = HashMap::new();
        for (name, what) in t
            .primary_key
            .iter()
            .map(|k| (&k.name, "key"))
            .chain(t.uniques.iter().map(|u| (&u.name, "key")))
        {
            constraints.entry(name).or_insert(what);
        }
        for c in &t.checks {
            let cloc = format!("{loc}, check {}", c.name);
            self.identifier(&cloc, "check", &c.name);
            self.constraint_name(&mut constraints, &c.name, "check", &cloc);
            if c.expression.trim().is_empty() {
                self.err(
                    ValidationErrorKind::Empty,
                    &cloc,
                    "the check expression is empty",
                );
            }
        }
        for fk in &t.foreign_keys {
            let floc = format!("{loc}, foreign key {}", fk.name);
            self.identifier(&floc, "foreign key", &fk.name);
            self.constraint_name(&mut constraints, &fk.name, "foreign key", &floc);
            self.foreign_key(t, fk, &floc);
        }
    }

    fn constraint_name<'n>(
        &mut self,
        names: &mut HashMap<&'n str, &'static str>,
        name: &'n str,
        what: &'static str,
        loc: &str,
    ) {
        match names.insert(name, what) {
            Some(first) if first == what => {
                self.err(ValidationErrorKind::DuplicateName, loc, "declared twice");
            }
            Some(first) => self.err(
                ValidationErrorKind::DuplicateName,
                loc,
                format!("`{name}` is already used by a {first} of this table (constraint names are shared)"),
            ),
            None => {}
        }
    }

    fn columns(&mut self, t: &Table, loc: &str) {
        let mut names = HashSet::new();
        let current: HashSet<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        let mut old_names = HashSet::new();
        for c in &t.columns {
            let cloc = format!("{loc}, column {}", c.name);
            self.identifier(&cloc, "column", &c.name);
            if !names.insert(&c.name) {
                self.err(ValidationErrorKind::DuplicateName, &cloc, "declared twice");
            }
            if let Some(old) = &c.renamed_from {
                if current.contains(old.as_str()) {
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
        if let Some(DefaultValue::Literal(lit)) = &c.default
            && let Err(message) = self.literal_fits(&c.ty, lit)
        {
            self.err(ValidationErrorKind::InvalidDefault, loc, message);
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
                if !self.enums.contains_key(name) {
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
        if columns.len() > MAX_INDEX_COLUMNS {
            self.err(
                ValidationErrorKind::LimitExceeded,
                loc,
                format!(
                    "{} columns; PostgreSQL allows at most {MAX_INDEX_COLUMNS} in a key",
                    columns.len()
                ),
            );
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
        if i.columns.len() + i.include.len() > MAX_INDEX_COLUMNS {
            self.err(
                ValidationErrorKind::LimitExceeded,
                &at,
                format!(
                    "{} columns (with `include`); PostgreSQL allows at most {MAX_INDEX_COLUMNS} in an index",
                    i.columns.len() + i.include.len()
                ),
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
        let Some(&target) = self.tables.get(&fk.references) else {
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
        if fk.columns.len() == fk.referenced_columns.len() {
            for (c, r) in fk.columns.iter().zip(&fk.referenced_columns) {
                if let (Some(from), Some(to)) = (t.find_column(c), target.find_column(r))
                    && !fk_types_compatible(&from.ty, &to.ty)
                {
                    self.err(
                        ValidationErrorKind::InvalidForeignKey,
                        loc,
                        format!(
                            "key columns `{c}` and `{r}` are of incompatible types: {} and {}",
                            from.ty, to.ty
                        ),
                    );
                }
            }
        } else {
            self.err(
                ValidationErrorKind::InvalidForeignKey,
                loc,
                format!(
                    "{} column(s) reference {} column(s); the counts must match",
                    fk.columns.len(),
                    fk.referenced_columns.len()
                ),
            );
        }
        if fk.columns.len() == fk.referenced_columns.len()
            && known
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

    fn sequence(&mut self, q: &Sequence) {
        let loc = format!("sequence {}", q.name);
        let bad = |this: &mut Self, message: String| {
            this.err(ValidationErrorKind::InvalidSequence, &loc, message);
        };
        let increment = q.increment.unwrap_or(1);
        if increment == 0 {
            bad(self, "INCREMENT must not be zero".into());
        }
        // PostgreSQL's defaults depend on the direction.
        let ascending = increment > 0;
        let min = q.min_value.unwrap_or(if ascending { 1 } else { i64::MIN });
        let max = q.max_value.unwrap_or(if ascending { i64::MAX } else { -1 });
        let start = q.start.unwrap_or(if ascending { min } else { max });
        // PostgreSQL also rejects MINVALUE equal to MAXVALUE; only a strictly inverted range is reported here
        // (docs/design.md, "Known differences").
        if min > max {
            bad(
                self,
                format!("MINVALUE ({min}) must be less than MAXVALUE ({max})"),
            );
        }
        if start < min {
            bad(
                self,
                format!("START value ({start}) cannot be less than MINVALUE ({min})"),
            );
        }
        if start > max {
            bad(
                self,
                format!("START value ({start}) cannot be greater than MAXVALUE ({max})"),
            );
        }
        if let Some(cache) = q.cache.filter(|c| *c < 1) {
            bad(self, format!("CACHE ({cache}) must be greater than zero"));
        }
    }

    /// `renamed_from` must name something that no other table, enum or sequence of the schema uses, and that no
    /// other table or enum is renamed from.
    fn renames(&mut self) {
        let m = self.model;
        let used: HashSet<(&str, &str)> = (m.tables.iter().map(|t| &t.name))
            .chain(m.enums.iter().map(|e| &e.name))
            .chain(m.sequences.iter().map(|q| &q.name))
            .map(|n| (n.schema.as_str(), n.name.as_str()))
            .collect();
        let mut renamed: HashSet<(&str, &str)> = HashSet::new();
        let items = (m.tables.iter().map(|t| (&t.name, &t.renamed_from, "table")))
            .chain(m.enums.iter().map(|e| (&e.name, &e.renamed_from, "enum")));
        for (name, old, what) in items {
            let Some(old) = old else { continue };
            let loc = format!("{what} {name}");
            if *old != name.name && used.contains(&(name.schema.as_str(), old.as_str())) {
                self.err(
                    ValidationErrorKind::InvalidRename,
                    &loc,
                    format!(
                        "`renamed_from = \"{old}\"` is still the name of another table, enum or sequence in schema `{}`",
                        name.schema
                    ),
                );
            }
            if !renamed.insert((name.schema.as_str(), old.as_str())) {
                self.err(
                    ValidationErrorKind::InvalidRename,
                    &loc,
                    format!("`{old}` is renamed twice"),
                );
            }
        }
    }

    /// Whether PostgreSQL accepts `lit` as the default of a column of type `ty`.
    fn literal_fits(&self, ty: &SqlType, lit: &Literal) -> Result<(), String> {
        let kind = match lit {
            Literal::Bool(_) => "boolean",
            Literal::Int(_) => "integer",
            Literal::Number(_) => "numeric",
            Literal::Text(_) => "text",
        };
        let wrong = || Err(format!("a {kind} default cannot be used for a {ty} column"));
        let text = if let Literal::Text(t) = lit {
            Some(t.as_str())
        } else {
            None
        };
        let invalid = |t: &str| Err(format!("invalid input syntax for type {ty}: \"{t}\""));
        match ty {
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => match (lit, text) {
                (Literal::Bool(_), _) => wrong(),
                (_, Some(t)) => match parse_int(t) {
                    Some(n) if int_range(ty).contains(&n) => Ok(()),
                    Some(_) => Err(format!("value \"{t}\" is out of range for type {ty}")),
                    None => invalid(t),
                },
                _ => Ok(()),
            },
            SqlType::Numeric { .. } | SqlType::Real | SqlType::DoublePrecision => match (lit, text)
            {
                (Literal::Bool(_), _) => wrong(),
                (_, Some(t)) if !is_number(t) => invalid(t),
                _ => Ok(()),
            },
            SqlType::Boolean => match (lit, text) {
                (Literal::Bool(_), _) => Ok(()),
                (_, Some(t)) if is_bool(t) => Ok(()),
                (_, Some(t)) => invalid(t),
                _ => wrong(),
            },
            SqlType::Text | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Custom(_) => Ok(()),
            SqlType::Uuid => match text {
                Some(t) if is_uuid(t) => Ok(()),
                Some(t) => invalid(t),
                None => wrong(),
            },
            SqlType::Enum(name) => match (text, self.enums.get(name)) {
                (None, _) => wrong(),
                (Some(t), Some(e)) if !e.values.iter().any(|v| v == t) => {
                    Err(format!("invalid input value for enum {name}: \"{t}\""))
                }
                _ => Ok(()),
            },
            // Dates, times, intervals, json, bytea, network types and arrays are written as text.
            _ if text.is_some() => Ok(()),
            _ => wrong(),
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
            if &o.name == d {
                self.err(
                    ValidationErrorKind::DependencyCycle,
                    &loc,
                    "depends on itself",
                );
            } else if !self.known_names.contains(d) {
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

fn int_range(ty: &SqlType) -> std::ops::RangeInclusive<i128> {
    match ty {
        SqlType::SmallInt => i128::from(i16::MIN)..=i128::from(i16::MAX),
        SqlType::Integer => i128::from(i32::MIN)..=i128::from(i32::MAX),
        _ => i128::from(i64::MIN)..=i128::from(i64::MAX),
    }
}

/// PostgreSQL's integer input: optional sign and surrounding spaces, decimal digits, or (PostgreSQL 16+) `0x`, `0o`
/// and `0b` prefixes and `_` between digits. The most lenient reading of PostgreSQL 15 to 17 is accepted.
fn parse_int(text: &str) -> Option<i128> {
    let t = text.trim();
    let (negative, body) = match t.as_bytes().first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let lower = body.to_ascii_lowercase();
    let (radix, digits) = match lower.get(..2) {
        Some("0x") => (16, &lower[2..]),
        Some("0o") => (8, &lower[2..]),
        Some("0b") => (2, &lower[2..]),
        _ => (10, &lower[..]),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let value = i128::from_str_radix(&digits.replace('_', ""), radix).ok()?;
    Some(if negative { -value } else { value })
}

/// `numeric` / `float` input: a decimal number with optional exponent, `NaN` or an infinity.
fn is_number(text: &str) -> bool {
    let t = text.trim();
    parse_int(t).is_some() || t.parse::<f64>().is_ok()
}

/// PostgreSQL's `parse_bool`: unambiguous prefixes of `true`, `false`, `yes`, `no`, `on`, `off`, and `1` / `0`.
fn is_bool(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    let prefix_of = |word: &str| !t.is_empty() && word.starts_with(&t);
    match t.as_str() {
        "1" | "0" => true,
        "o" => false,
        _ => {
            prefix_of("true")
                || prefix_of("false")
                || prefix_of("yes")
                || prefix_of("no")
                || prefix_of("on")
                || prefix_of("off")
        }
    }
}

/// PostgreSQL's `uuid` input: 32 hex digits, optionally in braces, with hyphens after any group of four.
fn is_uuid(text: &str) -> bool {
    let t = text.trim();
    let t = t
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or(t);
    let (mut digits, mut group) = (0, 0);
    for c in t.chars() {
        if c == '-' {
            if group != 4 {
                return false;
            }
            group = 0;
        } else if c.is_ascii_hexdigit() {
            digits += 1;
            group += 1;
            if group > 4 {
                return false;
            }
        } else {
            return false;
        }
    }
    digits == 32 && group > 0
}

/// Whether PostgreSQL can create a foreign key from a column of type `from` to one of type `to`: they share a btree
/// operator family or `from` converts implicitly to `to`. Custom types are given the benefit of the doubt.
fn fk_types_compatible(from: &SqlType, to: &SqlType) -> bool {
    use SqlType::{
        Array, BigInt, Boolean, Bytea, Char, Cidr, Custom, Date, DoublePrecision, Enum, Inet,
        Integer, Interval, Json, Jsonb, Numeric, Real, SmallInt, Text, Time, Timestamp, Uuid,
        Varchar,
    };
    let int = |t: &SqlType| matches!(t, SmallInt | Integer | BigInt);
    let float = |t: &SqlType| matches!(t, Real | DoublePrecision);
    let numeric = |t: &SqlType| matches!(t, Numeric { .. });
    let character = |t: &SqlType| matches!(t, Text | Varchar(_) | Char(_));
    let datetime = |t: &SqlType| matches!(t, Date | Timestamp { .. });
    match (from, to) {
        (Custom(_), _) | (_, Custom(_)) => true,
        (Array(a), Array(b)) => fk_types_compatible(a, b),
        (Array(_), _) | (_, Array(_)) => false,
        (Enum(a), Enum(b)) => a == b,
        (a, b) if int(a) => int(b) || numeric(b) || float(b),
        (a, b) if numeric(a) => numeric(b) || float(b),
        (a, b) if float(a) => float(b),
        (a, b) if character(a) => character(b),
        (a, b) if datetime(a) => datetime(b),
        (Boolean, Boolean)
        | (Uuid, Uuid)
        | (Bytea, Bytea)
        | (Json, Json)
        | (Jsonb, Jsonb)
        | (Interval { .. }, Interval { .. })
        | (Inet | Cidr, Inet | Cidr)
        | (
            Time {
                with_time_zone: false,
                ..
            },
            Time { .. },
        )
        | (
            Time {
                with_time_zone: true,
                ..
            },
            Time {
                with_time_zone: true,
                ..
            },
        ) => true,
        _ => false,
    }
}
