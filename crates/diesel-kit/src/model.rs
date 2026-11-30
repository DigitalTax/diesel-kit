//! The in-memory schema model.
//!
//! Every type has public fields (read access for the snapshot, `schema.rs` and migration generators) and builder
//! methods (write access). Types are `#[non_exhaustive]`, so they can only be built through their constructors and
//! can grow without breaking downstream code. The [`schema!`](crate::schema) macro expands to these builders.

use std::fmt;

use crate::pgname;

/// A schema-qualified name such as `public.invoices`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct ObjectName {
    /// The PostgreSQL schema (namespace), `public` by default.
    pub schema: String,
    /// The object name inside the schema.
    pub name: String,
}

impl ObjectName {
    /// The schema used when none is given.
    pub const PUBLIC: &'static str = "public";

    /// A name in an explicit schema.
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }

    /// A name in the `public` schema.
    pub fn public(name: impl Into<String>) -> Self {
        Self::new(Self::PUBLIC, name)
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.schema, self.name)
    }
}

/// The whole database definition: what `generate` snapshots and diffs.
///
/// Items keep the order in which they were added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Model {
    /// Declared PostgreSQL schemas other than `public`.
    pub schemas: Vec<String>,
    /// Enum types.
    pub enums: Vec<Enum>,
    /// Standalone sequences (identity sequences are not listed here).
    pub sequences: Vec<Sequence>,
    /// Tables.
    pub tables: Vec<Table>,
    /// Named raw-SQL objects (functions, triggers, policies, grants, ...).
    pub objects: Vec<SqlObject>,
}

impl Model {
    /// An empty model.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares a PostgreSQL schema other than `public`.
    #[must_use]
    pub fn with_schema(mut self, name: impl Into<String>) -> Self {
        self.schemas.push(name.into());
        self
    }

    /// Adds an enum type.
    #[must_use]
    pub fn with_enum(mut self, value: Enum) -> Self {
        self.enums.push(value);
        self
    }

    /// Adds a sequence.
    #[must_use]
    pub fn with_sequence(mut self, value: Sequence) -> Self {
        self.sequences.push(value);
        self
    }

    /// Adds a table.
    #[must_use]
    pub fn with_table(mut self, value: Table) -> Self {
        self.tables.push(value);
        self
    }

    /// Adds a raw-SQL object.
    #[must_use]
    pub fn with_object(mut self, value: SqlObject) -> Self {
        self.objects.push(value);
        self
    }

    /// Looks a table up by name.
    #[must_use]
    pub fn find_table(&self, name: &ObjectName) -> Option<&Table> {
        self.tables.iter().find(|t| &t.name == name)
    }

    /// Looks an enum up by name.
    #[must_use]
    pub fn find_enum(&self, name: &ObjectName) -> Option<&Enum> {
        self.enums.iter().find(|e| &e.name == name)
    }
}

/// An enum type.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Enum {
    /// Qualified name.
    pub name: ObjectName,
    /// Labels, in declaration order.
    pub values: Vec<String>,
    /// Previous name, when this enum was renamed.
    pub renamed_from: Option<String>,
}

impl Enum {
    /// An enum with the given labels.
    pub fn new<S: Into<String>>(name: ObjectName, values: impl IntoIterator<Item = S>) -> Self {
        Self {
            name,
            values: values.into_iter().map(Into::into).collect(),
            renamed_from: None,
        }
    }

    /// Records the previous name so a migration renames instead of dropping and creating.
    #[must_use]
    pub fn renamed_from(mut self, old: impl Into<String>) -> Self {
        self.renamed_from = Some(old.into());
        self
    }
}

/// A standalone sequence. `None` options use the PostgreSQL defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sequence {
    /// Qualified name.
    pub name: ObjectName,
    /// `START WITH`.
    pub start: Option<i64>,
    /// `INCREMENT BY`.
    pub increment: Option<i64>,
    /// `MINVALUE`.
    pub min_value: Option<i64>,
    /// `MAXVALUE`.
    pub max_value: Option<i64>,
    /// `CACHE`.
    pub cache: Option<i64>,
    /// `CYCLE`.
    pub cycle: bool,
}

impl Sequence {
    /// A sequence with default options.
    #[must_use]
    pub fn new(name: ObjectName) -> Self {
        Self {
            name,
            start: None,
            increment: None,
            min_value: None,
            max_value: None,
            cache: None,
            cycle: false,
        }
    }

    /// Sets `START WITH`.
    #[must_use]
    pub fn start(mut self, value: i64) -> Self {
        self.start = Some(value);
        self
    }

    /// Sets `INCREMENT BY`.
    #[must_use]
    pub fn increment(mut self, value: i64) -> Self {
        self.increment = Some(value);
        self
    }

    /// Sets `MINVALUE`.
    #[must_use]
    pub fn min_value(mut self, value: i64) -> Self {
        self.min_value = Some(value);
        self
    }

    /// Sets `MAXVALUE`.
    #[must_use]
    pub fn max_value(mut self, value: i64) -> Self {
        self.max_value = Some(value);
        self
    }

    /// Sets `CACHE`.
    #[must_use]
    pub fn cache(mut self, value: i64) -> Self {
        self.cache = Some(value);
        self
    }

    /// Makes the sequence cycle.
    #[must_use]
    pub fn cycle(mut self) -> Self {
        self.cycle = true;
        self
    }
}

/// The category of a [`SqlObject`]; it only orders and labels, the SQL text is what is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SqlObjectKind {
    /// `CREATE FUNCTION` / `PROCEDURE`.
    Function,
    /// `CREATE TRIGGER`.
    Trigger,
    /// `CREATE POLICY` (row-level security).
    Policy,
    /// `GRANT` / `REVOKE`.
    Grant,
    /// `CREATE VIEW` / `MATERIALIZED VIEW`.
    View,
    /// `CREATE EXTENSION`.
    Extension,
    /// Anything else.
    Other,
}

/// A named raw-SQL object, carried as text and diffed by content.
///
/// The name is the identity used to match it across snapshots; it does not have to be the SQL object's own name
/// (two triggers on different tables may share one), but it must be unique in the model.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SqlObject {
    /// Identity of the object.
    pub name: ObjectName,
    /// Category.
    pub kind: SqlObjectKind,
    /// SQL that creates (or replaces) the object.
    pub create: String,
    /// SQL that removes it; needed to drop or recreate the object when its definition changes.
    pub drop: Option<String>,
    /// Tables, enums, sequences or other objects that must exist first.
    pub depends_on: Vec<ObjectName>,
}

impl SqlObject {
    /// An object created by `create`.
    pub fn new(name: ObjectName, kind: SqlObjectKind, create: impl Into<String>) -> Self {
        Self {
            name,
            kind,
            create: create.into(),
            drop: None,
            depends_on: Vec::new(),
        }
    }

    /// Sets the SQL that removes the object.
    #[must_use]
    pub fn drop_sql(mut self, sql: impl Into<String>) -> Self {
        self.drop = Some(sql.into());
        self
    }

    /// Declares what must exist before this object is created.
    #[must_use]
    pub fn depends_on(mut self, names: impl IntoIterator<Item = ObjectName>) -> Self {
        self.depends_on.extend(names);
        self
    }
}

/// A table.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Table {
    /// Qualified name.
    pub name: ObjectName,
    /// Columns, in declaration order.
    pub columns: Vec<Column>,
    /// Primary key, if any.
    pub primary_key: Option<PrimaryKey>,
    /// Unique constraints.
    pub uniques: Vec<Unique>,
    /// Indexes (unique constraints are not repeated here).
    pub indexes: Vec<Index>,
    /// Check constraints.
    pub checks: Vec<Check>,
    /// Foreign keys.
    pub foreign_keys: Vec<ForeignKey>,
    /// `ENABLE ROW LEVEL SECURITY`.
    pub rls_enabled: bool,
    /// Previous name, when this table was renamed.
    pub renamed_from: Option<String>,
}

impl Table {
    /// An empty table.
    #[must_use]
    pub fn new(name: ObjectName) -> Self {
        Self {
            name,
            columns: Vec::new(),
            primary_key: None,
            uniques: Vec::new(),
            indexes: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            rls_enabled: false,
            renamed_from: None,
        }
    }

    /// Adds a column.
    #[must_use]
    pub fn column(mut self, value: Column) -> Self {
        self.columns.push(value);
        self
    }

    /// Names of the relations this table owns or lives next to: the table, its keys' indexes and its indexes.
    fn relation_name_taken(&self, name: &str) -> bool {
        self.name.name == name
            || self.primary_key.as_ref().is_some_and(|k| k.name == name)
            || self.uniques.iter().any(|u| u.name == name)
            || self.indexes.iter().any(|i| i.name == name)
    }

    /// Names of the table's constraints.
    fn constraint_name_taken(&self, name: &str) -> bool {
        self.primary_key.as_ref().is_some_and(|k| k.name == name)
            || self.uniques.iter().any(|u| u.name == name)
            || self.checks.iter().any(|c| c.name == name)
            || self.foreign_keys.iter().any(|f| f.name == name)
    }

    /// Sets the primary key. Unnamed keys get PostgreSQL's default name, `<table>_pkey`, shortened to 63 bytes and
    /// numbered (`_pkey1`) when the name is taken, as `ChooseRelationName` does.
    #[must_use]
    pub fn primary_key(mut self, mut value: PrimaryKey) -> Self {
        if value.name.is_empty() {
            value.name = pgname::choose_pkey_name(&self.name.name, |n| {
                self.relation_name_taken(n) || self.constraint_name_taken(n)
            });
        }
        self.primary_key = Some(value);
        self
    }

    /// Adds a unique constraint. Unnamed ones get PostgreSQL's default name, `<table>_<columns>_key`, shortened to 63
    /// bytes and numbered (`_key1`) when the name is taken.
    #[must_use]
    pub fn unique(mut self, mut value: Unique) -> Self {
        if value.name.is_empty() {
            value.name = pgname::choose_name(&self.name.name, &value.columns, "key", |n| {
                self.relation_name_taken(n) || self.constraint_name_taken(n)
            });
        }
        self.uniques.push(value);
        self
    }

    /// Adds an index.
    #[must_use]
    pub fn index(mut self, value: Index) -> Self {
        self.indexes.push(value);
        self
    }

    /// Adds a check constraint.
    #[must_use]
    pub fn check(mut self, value: Check) -> Self {
        self.checks.push(value);
        self
    }

    /// Adds a foreign key. Unnamed ones get PostgreSQL's default name, `<table>_<columns>_fkey`, shortened to 63 bytes
    /// and numbered (`_fkey1`) when the name is taken by another constraint of the table.
    #[must_use]
    pub fn foreign_key(mut self, mut value: ForeignKey) -> Self {
        if value.name.is_empty() {
            value.name = pgname::choose_name(&self.name.name, &value.columns, "fkey", |n| {
                self.constraint_name_taken(n)
            });
        }
        self.foreign_keys.push(value);
        self
    }

    /// Enables row-level security on the table.
    #[must_use]
    pub fn row_level_security(mut self) -> Self {
        self.rls_enabled = true;
        self
    }

    /// Records the previous name so a migration renames instead of dropping and creating.
    #[must_use]
    pub fn renamed_from(mut self, old: impl Into<String>) -> Self {
        self.renamed_from = Some(old.into());
        self
    }

    /// Looks a column up by name.
    #[must_use]
    pub fn find_column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

/// A column.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Column {
    /// Column name.
    pub name: String,
    /// PostgreSQL type.
    pub ty: SqlType,
    /// `NOT NULL`.
    pub not_null: bool,
    /// `DEFAULT`.
    pub default: Option<DefaultValue>,
    /// `GENERATED ALWAYS AS (expr) STORED`: the expression.
    pub generated: Option<String>,
    /// `GENERATED ... AS IDENTITY`.
    pub identity: Option<IdentityKind>,
    /// Previous name, when this column was renamed.
    pub renamed_from: Option<String>,
}

impl Column {
    /// A nullable column without default.
    pub fn new(name: impl Into<String>, ty: SqlType) -> Self {
        Self {
            name: name.into(),
            ty,
            not_null: false,
            default: None,
            generated: None,
            identity: None,
            renamed_from: None,
        }
    }

    /// Adds `NOT NULL`.
    #[must_use]
    pub fn not_null(mut self) -> Self {
        self.not_null = true;
        self
    }

    /// Sets a literal default.
    #[must_use]
    pub fn default_literal(mut self, value: impl Into<Literal>) -> Self {
        self.default = Some(DefaultValue::Literal(value.into()));
        self
    }

    /// Sets a SQL-expression default such as `now()`.
    #[must_use]
    pub fn default_sql(mut self, expr: impl Into<String>) -> Self {
        self.default = Some(DefaultValue::Sql(expr.into()));
        self
    }

    /// Makes the column a stored generated column.
    #[must_use]
    pub fn generated_always_as(mut self, expr: impl Into<String>) -> Self {
        self.generated = Some(expr.into());
        self
    }

    /// Makes the column an identity column (which PostgreSQL always creates `NOT NULL`).
    #[must_use]
    pub fn identity(mut self, kind: IdentityKind) -> Self {
        self.identity = Some(kind);
        self.not_null = true;
        self
    }

    /// Records the previous name so a migration renames instead of dropping and creating.
    #[must_use]
    pub fn renamed_from(mut self, old: impl Into<String>) -> Self {
        self.renamed_from = Some(old.into());
        self
    }
}

/// `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IdentityKind {
    /// `GENERATED ALWAYS`.
    Always,
    /// `GENERATED BY DEFAULT`.
    ByDefault,
}

/// A column default.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DefaultValue {
    /// A literal value.
    Literal(Literal),
    /// A SQL expression, kept verbatim (`now()`, `gen_random_uuid()`, `'{}'::jsonb`, ...).
    Sql(String),
}

/// A literal default value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Literal {
    /// `true` / `false`.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A decimal number, kept as written to avoid float rounding.
    Number(String),
    /// A string (quoted when rendered).
    Text(String),
}

impl From<bool> for Literal {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i64> for Literal {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<&str> for Literal {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}

impl From<String> for Literal {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}

/// A PostgreSQL column type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SqlType {
    /// `smallint` (int2).
    SmallInt,
    /// `integer` (int4).
    Integer,
    /// `bigint` (int8).
    BigInt,
    /// `numeric(precision, scale)`; both optional.
    Numeric {
        /// Total digits.
        precision: Option<u32>,
        /// Digits after the decimal point.
        scale: Option<u32>,
    },
    /// `real`.
    Real,
    /// `double precision`.
    DoublePrecision,
    /// `boolean`.
    Boolean,
    /// `text`.
    Text,
    /// `varchar(n)`; unbounded when `None`.
    Varchar(Option<u32>),
    /// `char(n)`; one character when `None`.
    Char(Option<u32>),
    /// `uuid`.
    Uuid,
    /// `date`.
    Date,
    /// `time [(p)] [with time zone]`.
    Time {
        /// Fractional-second digits.
        precision: Option<u32>,
        /// `with time zone`.
        with_time_zone: bool,
    },
    /// `timestamp [(p)] [with time zone]`.
    Timestamp {
        /// Fractional-second digits.
        precision: Option<u32>,
        /// `with time zone`.
        with_time_zone: bool,
    },
    /// `interval [(p)]`.
    Interval {
        /// Fractional-second digits.
        precision: Option<u32>,
    },
    /// `bytea`.
    Bytea,
    /// `json`.
    Json,
    /// `jsonb`.
    Jsonb,
    /// `inet`.
    Inet,
    /// `cidr`.
    Cidr,
    /// A user-declared enum.
    Enum(ObjectName),
    /// Any other type, rendered verbatim (`citext`, `ltree`, `vector(3)`, ...).
    Custom(String),
    /// An array of the inner type; nest for several dimensions.
    Array(Box<SqlType>),
}

impl SqlType {
    /// Wraps the type in one array dimension.
    #[must_use]
    pub fn array(self) -> Self {
        Self::Array(Box::new(self))
    }
}

/// `time`, `timestamp` and `interval` as `format_type()` prints them: the precision goes before `with[out] time zone`.
fn with_precision(
    f: &mut fmt::Formatter<'_>,
    base: &str,
    precision: Option<u32>,
    zone: Option<bool>,
) -> fmt::Result {
    f.write_str(base)?;
    if let Some(p) = precision {
        write!(f, "({p})")?;
    }
    match zone {
        Some(true) => f.write_str(" with time zone"),
        Some(false) => f.write_str(" without time zone"),
        None => Ok(()),
    }
}

/// Renders the type the way PostgreSQL's `format_type()` prints it (`character varying(32)`, `numeric(10,2)`,
/// `timestamp(3) without time zone`), which is also the canonical text used in snapshots and migrations.
///
/// Enum names are schema-qualified outside `public` and quoted only when PostgreSQL would quote them. Array
/// dimensions are not part of a PostgreSQL type, so `integer[][]` is `integer[]`. [`SqlType::Custom`] is verbatim.
impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SmallInt => f.write_str("smallint"),
            Self::Integer => f.write_str("integer"),
            Self::BigInt => f.write_str("bigint"),
            Self::Numeric {
                precision: None, ..
            } => f.write_str("numeric"),
            Self::Numeric {
                precision: Some(p),
                scale,
            } => write!(f, "numeric({p},{})", scale.unwrap_or(0)),
            Self::Real => f.write_str("real"),
            Self::DoublePrecision => f.write_str("double precision"),
            Self::Boolean => f.write_str("boolean"),
            Self::Text => f.write_str("text"),
            Self::Varchar(None) => f.write_str("character varying"),
            Self::Varchar(Some(n)) => write!(f, "character varying({n})"),
            Self::Char(None) => f.write_str("character(1)"),
            Self::Char(Some(n)) => write!(f, "character({n})"),
            Self::Uuid => f.write_str("uuid"),
            Self::Date => f.write_str("date"),
            Self::Time {
                precision,
                with_time_zone,
            } => with_precision(f, "time", *precision, Some(*with_time_zone)),
            Self::Timestamp {
                precision,
                with_time_zone,
            } => with_precision(f, "timestamp", *precision, Some(*with_time_zone)),
            Self::Interval { precision } => with_precision(f, "interval", *precision, None),
            Self::Bytea => f.write_str("bytea"),
            Self::Json => f.write_str("json"),
            Self::Jsonb => f.write_str("jsonb"),
            Self::Inet => f.write_str("inet"),
            Self::Cidr => f.write_str("cidr"),
            Self::Enum(name) if name.schema == ObjectName::PUBLIC => {
                f.write_str(&pgname::quote_identifier(&name.name))
            }
            Self::Enum(name) => write!(
                f,
                "{}.{}",
                pgname::quote_identifier(&name.schema),
                pgname::quote_identifier(&name.name)
            ),
            Self::Custom(sql) => f.write_str(sql),
            Self::Array(inner) => {
                let mut element = &**inner;
                while let Self::Array(next) = element {
                    element = next;
                }
                write!(f, "{element}[]")
            }
        }
    }
}

/// A primary key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PrimaryKey {
    /// Constraint name (empty until the key is added to a [`Table`], which fills in the default).
    pub name: String,
    /// Key columns, in order.
    pub columns: Vec<String>,
}

impl PrimaryKey {
    /// A primary key over the given columns.
    pub fn new<S: Into<String>>(columns: impl IntoIterator<Item = S>) -> Self {
        Self {
            name: String::new(),
            columns: columns.into_iter().map(Into::into).collect(),
        }
    }

    /// Names the constraint.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

/// A unique constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Unique {
    /// Constraint name (empty until the constraint is added to a [`Table`], which fills in the default).
    pub name: String,
    /// Columns, in order.
    pub columns: Vec<String>,
    /// `NULLS NOT DISTINCT`.
    pub nulls_not_distinct: bool,
}

impl Unique {
    /// A unique constraint over the given columns.
    pub fn new<S: Into<String>>(columns: impl IntoIterator<Item = S>) -> Self {
        Self {
            name: String::new(),
            columns: columns.into_iter().map(Into::into).collect(),
            nulls_not_distinct: false,
        }
    }

    /// Names the constraint.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Treats nulls as equal (`NULLS NOT DISTINCT`).
    #[must_use]
    pub fn nulls_not_distinct(mut self) -> Self {
        self.nulls_not_distinct = true;
        self
    }
}

/// A check constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Check {
    /// Constraint name.
    pub name: String,
    /// The boolean SQL expression.
    pub expression: String,
}

impl Check {
    /// A named check constraint.
    pub fn new(name: impl Into<String>, expression: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            expression: expression.into(),
        }
    }
}

/// An index access method.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum IndexMethod {
    /// `btree` (the PostgreSQL default).
    #[default]
    Btree,
    /// `hash`.
    Hash,
    /// `gist`.
    Gist,
    /// `spgist`.
    SpGist,
    /// `gin`.
    Gin,
    /// `brin`.
    Brin,
    /// An extension's access method, lower-cased.
    Other(String),
}

impl IndexMethod {
    /// Maps a method name (case-insensitive) to its variant.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "btree" => Self::Btree,
            "hash" => Self::Hash,
            "gist" => Self::Gist,
            "spgist" => Self::SpGist,
            "gin" => Self::Gin,
            "brin" => Self::Brin,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// What an index column is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexKey {
    /// A table column.
    Column(String),
    /// A SQL expression such as `lower(email)`.
    Expression(String),
}

/// Sort order of an index column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum SortOrder {
    /// Ascending (default).
    #[default]
    Asc,
    /// Descending.
    Desc,
}

/// Where nulls sort in an index column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NullsOrder {
    /// `NULLS FIRST`.
    First,
    /// `NULLS LAST`.
    Last,
}

/// One column (or expression) of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexColumn {
    /// Column or expression.
    pub key: IndexKey,
    /// `ASC` / `DESC`.
    pub order: SortOrder,
    /// Explicit `NULLS FIRST` / `NULLS LAST`; `None` leaves the PostgreSQL default.
    pub nulls: Option<NullsOrder>,
    /// Operator class (`text_pattern_ops`, `gin_trgm_ops`, ...).
    pub opclass: Option<String>,
}

impl IndexColumn {
    fn with_key(key: IndexKey) -> Self {
        Self {
            key,
            order: SortOrder::Asc,
            nulls: None,
            opclass: None,
        }
    }

    /// An index over a column.
    pub fn column(name: impl Into<String>) -> Self {
        Self::with_key(IndexKey::Column(name.into()))
    }

    /// An index over an expression.
    pub fn expression(sql: impl Into<String>) -> Self {
        Self::with_key(IndexKey::Expression(sql.into()))
    }

    /// Sorts descending.
    #[must_use]
    pub fn desc(mut self) -> Self {
        self.order = SortOrder::Desc;
        self
    }

    /// Sets the null ordering.
    #[must_use]
    pub fn nulls(mut self, nulls: NullsOrder) -> Self {
        self.nulls = Some(nulls);
        self
    }

    /// Sets the operator class.
    #[must_use]
    pub fn opclass(mut self, opclass: impl Into<String>) -> Self {
        self.opclass = Some(opclass.into());
        self
    }
}

/// An index.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Index {
    /// Index name.
    pub name: String,
    /// Indexed columns / expressions, in order.
    pub columns: Vec<IndexColumn>,
    /// `UNIQUE`.
    pub unique: bool,
    /// Access method.
    pub method: IndexMethod,
    /// Partial-index predicate (`WHERE ...`).
    pub where_clause: Option<String>,
    /// `INCLUDE` columns.
    pub include: Vec<String>,
}

impl Index {
    /// A named btree index.
    pub fn new(name: impl Into<String>, columns: impl IntoIterator<Item = IndexColumn>) -> Self {
        Self {
            name: name.into(),
            columns: columns.into_iter().collect(),
            unique: false,
            method: IndexMethod::Btree,
            where_clause: None,
            include: Vec::new(),
        }
    }

    /// Makes the index unique.
    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Sets the access method.
    #[must_use]
    pub fn method(mut self, method: IndexMethod) -> Self {
        self.method = method;
        self
    }

    /// Makes the index partial.
    #[must_use]
    pub fn where_clause(mut self, predicate: impl Into<String>) -> Self {
        self.where_clause = Some(predicate.into());
        self
    }

    /// Adds `INCLUDE` columns.
    #[must_use]
    pub fn include<S: Into<String>>(mut self, columns: impl IntoIterator<Item = S>) -> Self {
        self.include.extend(columns.into_iter().map(Into::into));
        self
    }
}

/// `ON DELETE` / `ON UPDATE` action of a foreign key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ReferentialAction {
    /// `NO ACTION` (the PostgreSQL default).
    #[default]
    NoAction,
    /// `RESTRICT`.
    Restrict,
    /// `CASCADE`.
    Cascade,
    /// `SET NULL`.
    SetNull,
    /// `SET DEFAULT`.
    SetDefault,
}

/// When a deferrable foreign key is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Deferral {
    /// `DEFERRABLE INITIALLY IMMEDIATE`.
    InitiallyImmediate,
    /// `DEFERRABLE INITIALLY DEFERRED`.
    InitiallyDeferred,
}

/// A foreign key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForeignKey {
    /// Constraint name (empty until the key is added to a [`Table`], which fills in the default).
    pub name: String,
    /// Referencing columns.
    pub columns: Vec<String>,
    /// Referenced table.
    pub references: ObjectName,
    /// Referenced columns, positionally matching `columns`.
    pub referenced_columns: Vec<String>,
    /// `ON DELETE`.
    pub on_delete: ReferentialAction,
    /// `ON UPDATE`.
    pub on_update: ReferentialAction,
    /// `DEFERRABLE`; `None` means `NOT DEFERRABLE`.
    pub deferral: Option<Deferral>,
}

impl ForeignKey {
    /// A foreign key from `columns` to `referenced_columns` of `references`.
    pub fn new<A: Into<String>, B: Into<String>>(
        columns: impl IntoIterator<Item = A>,
        references: ObjectName,
        referenced_columns: impl IntoIterator<Item = B>,
    ) -> Self {
        Self {
            name: String::new(),
            columns: columns.into_iter().map(Into::into).collect(),
            references,
            referenced_columns: referenced_columns.into_iter().map(Into::into).collect(),
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
            deferral: None,
        }
    }

    /// Names the constraint.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets `ON DELETE`.
    #[must_use]
    pub fn on_delete(mut self, action: ReferentialAction) -> Self {
        self.on_delete = action;
        self
    }

    /// Sets `ON UPDATE`.
    #[must_use]
    pub fn on_update(mut self, action: ReferentialAction) -> Self {
        self.on_update = action;
        self
    }

    /// Makes the key deferrable.
    #[must_use]
    pub fn deferrable(mut self, deferral: Deferral) -> Self {
        self.deferral = Some(deferral);
        self
    }
}
