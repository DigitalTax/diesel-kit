//! Diesel's `schema.rs`, generated from a [`Model`] without a database.
//!
//! The output is what `diesel print-schema` (`diesel_cli` 2.4.0, default options) prints for a database migrated from the
//! same model, formatted the way the `rustfmt` that `diesel` pipes its output through formats it. See
//! `docs/schema-rs.md` for the rules and the known differences.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};

use crate::model::{Column, Enum, ForeignKey, Model, ObjectName, SqlType, Table};

/// Most columns of one table that Diesel 2.4.0 can compile (`128-column-tables`).
const MAX_COLUMNS: usize = 128;

const HEADER: &str = "// @generated automatically by Diesel CLI.\n";

/// Options of [`Model::schema_rs`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaRsOptions {
    /// Emit a `pub mod rust_types` with a Rust enum (`diesel::types::Enum`) per PostgreSQL enum, as `diesel
    /// print-schema` does by default (`--no-generate-rust-enum-types` turns it off). Default: `true`.
    pub rust_enums: bool,
}

impl Default for SchemaRsOptions {
    fn default() -> Self {
        Self { rust_enums: true }
    }
}

impl SchemaRsOptions {
    /// Sets [`rust_enums`](Self::rust_enums).
    #[must_use]
    pub fn rust_enums(mut self, value: bool) -> Self {
        self.rust_enums = value;
        self
    }
}

/// The Cargo feature of `diesel` that the generated tables need, because of their widest table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColumnCountFeature {
    /// Up to 32 columns: `32-column-tables`, enabled by default.
    Default32,
    /// Up to 64 columns: `64-column-tables`.
    Columns64,
    /// Up to 128 columns: `128-column-tables`.
    Columns128,
}

impl ColumnCountFeature {
    /// The feature to enable, `None` when Diesel's default is enough.
    #[must_use]
    pub fn cargo_feature(self) -> Option<&'static str> {
        match self {
            Self::Default32 => None,
            Self::Columns64 => Some("64-column-tables"),
            Self::Columns128 => Some("128-column-tables"),
        }
    }

    fn for_columns(max_columns: usize) -> Self {
        match max_columns {
            0..=32 => Self::Default32,
            33..=64 => Self::Columns64,
            _ => Self::Columns128,
        }
    }
}

/// A generated `schema.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaRs {
    /// The file contents.
    pub source: String,
    /// The number of columns of the widest table.
    pub max_columns: usize,
    /// What `diesel` needs enabled to compile [`source`](Self::source).
    pub column_feature: ColumnCountFeature,
}

/// Why a model cannot be turned into a `schema.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaRsError {
    /// Diesel only supports tables with a primary key (`diesel print-schema` fails the same way).
    NoPrimaryKey(ObjectName),
    /// A primary key names a column the table does not have.
    UnknownColumn {
        /// The table.
        table: ObjectName,
        /// The missing column.
        column: String,
    },
    /// A column uses an enum the model does not declare.
    UnknownEnum {
        /// The table.
        table: ObjectName,
        /// The column.
        column: String,
        /// The enum.
        enum_name: ObjectName,
    },
    /// A custom type's SQL could not be read as a PostgreSQL type name.
    UnparsableType {
        /// The table.
        table: ObjectName,
        /// The column.
        column: String,
        /// The SQL as written.
        sql: String,
    },
    /// Two different PostgreSQL types get the same Rust name in one module (`diesel print-schema` silently keeps one).
    TypeNameCollision {
        /// The Rust name.
        rust_name: String,
        /// One of the two types, as `schema.name` or `name`.
        first: String,
        /// The other one.
        second: String,
    },
    /// Columns of a table that cannot all exist in the generated `table!`: two of them get the same Rust name, or one
    /// is a name the macro uses itself (`q`, `star`, ...).
    ColumnNameClash {
        /// The table.
        table: ObjectName,
        /// The SQL names of the columns involved.
        columns: Vec<String>,
        /// What clashes.
        reason: String,
    },
    /// Tables of one schema that get the same Rust name.
    TableNameClash {
        /// The SQL names of the tables.
        tables: Vec<ObjectName>,
        /// The Rust name.
        rust_name: String,
    },
    /// A table has more columns than Diesel 2.4.0 supports (128, with `128-column-tables`).
    TooManyColumns {
        /// The table.
        table: ObjectName,
        /// Its number of columns.
        columns: usize,
    },
    /// A name that cannot be written as a Rust identifier of the generated kind (it maps to nothing, or to non-ASCII
    /// characters that `diesel::sql_types::SqlType`'s derive cannot handle).
    InvalidName {
        /// What the name is for (`table`, `column`, `type`, `enum variant`).
        kind: &'static str,
        /// The name as written.
        name: String,
        /// Why it cannot be used.
        reason: &'static str,
    },
    /// Items of one Rust module (tables, schema modules, `sql_types`, `rust_types`) with the same name.
    ModuleNameClash {
        /// The Rust name.
        name: String,
        /// What claims it.
        items: Vec<String>,
    },
    /// Two labels of an enum get the same Rust variant name.
    DuplicateVariant {
        /// The enum.
        enum_name: ObjectName,
        /// The Rust variant name.
        variant: String,
    },
}

impl fmt::Display for SchemaRsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPrimaryKey(table) => {
                write!(f, "table {table} has no primary key; Diesel needs one")
            }
            Self::UnknownColumn { table, column } => {
                write!(
                    f,
                    "primary key of {table} names unknown column \"{column}\""
                )
            }
            Self::UnknownEnum {
                table,
                column,
                enum_name,
            } => write!(
                f,
                "column \"{column}\" of {table} uses undeclared enum {enum_name}"
            ),
            Self::UnparsableType { table, column, sql } => {
                write!(
                    f,
                    "column \"{column}\" of {table}: cannot read type `{sql}`"
                )
            }
            Self::TypeNameCollision {
                rust_name,
                first,
                second,
            } => write!(f, "types {first} and {second} both become `{rust_name}`"),
            Self::ColumnNameClash {
                table,
                columns,
                reason,
            } => write!(
                f,
                "columns {columns:?} of {table} cannot be generated: {reason}"
            ),
            Self::TooManyColumns { table, columns } => {
                write!(
                    f,
                    "table {table} has {columns} columns; Diesel 2.4.0 supports at most 128"
                )
            }
            Self::InvalidName { kind, name, reason } => write!(f, "{kind} name {name:?}: {reason}"),
            Self::ModuleNameClash { name, items } => {
                write!(f, "{items:?} all become the Rust item `{name}`")
            }
            Self::TableNameClash { tables, rust_name } => {
                write!(f, "tables {tables:?} all become `{rust_name}`")
            }
            Self::DuplicateVariant { enum_name, variant } => {
                write!(f, "two labels of enum {enum_name} both become `{variant}`")
            }
        }
    }
}

impl std::error::Error for SchemaRsError {}

impl Model {
    /// Generates Diesel's `schema.rs` for this model, offline and deterministically.
    ///
    /// The `public` schema comes first at the top level and every other schema with tables follows as `pub mod
    /// <schema> { .. }`, each exactly as one `diesel print-schema` run (`--schema <schema>`) prints it. Tables whose
    /// name starts with `__` are skipped, as `diesel print-schema` does.
    ///
    /// # Errors
    ///
    /// See [`SchemaRsError`]: a table without a primary key, a primary key or enum that does not exist, a type that
    /// cannot be read, or names that would collide in the generated Rust.
    pub fn schema_rs(&self, options: &SchemaRsOptions) -> Result<SchemaRs, SchemaRsError> {
        let schemas: BTreeSet<&str> = self
            .tables
            .iter()
            .filter(|t| t.name.schema != ObjectName::PUBLIC && !is_hidden(&t.name.name))
            .map(|t| t.name.schema.as_str())
            .collect();
        let mut order = vec![ObjectName::PUBLIC];
        order.extend(schemas);
        let mut sections = Vec::new();
        for schema in order {
            if let Some(section) = Section::build(self, schema, options)? {
                sections.push(section);
            }
        }
        // Everything one scope defines: tables and schema modules (top level only) are modules, next to the
        // generated `sql_types` and `rust_types`.
        let modules: Vec<(String, String)> = sections
            .iter()
            .filter(|s| s.schema != ObjectName::PUBLIC)
            .map(|s| {
                (
                    rust_name(s.schema, Kind::Schema, None),
                    format!("schema {}", s.schema),
                )
            })
            .collect();
        let mut scopes: Vec<Option<&Section<'_>>> = sections.iter().map(Some).collect();
        if !sections.iter().any(|s| s.schema == ObjectName::PUBLIC) {
            scopes.push(None); // the top level exists even without public tables: it holds the schema modules
        }
        for section in scopes {
            let mut items: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let Some(section) = section else {
                for (name, what) in &modules {
                    items.entry(name.clone()).or_default().push(what.clone());
                }
                if let Some((name, items)) = items.into_iter().find(|(_, v)| v.len() > 1) {
                    return Err(SchemaRsError::ModuleNameClash { name, items });
                }
                continue;
            };
            for t in &section.tables {
                items
                    .entry(t.rust.clone())
                    .or_default()
                    .push(format!("table {}", t.table.name));
            }
            if !section.types.is_empty() {
                items
                    .entry("sql_types".into())
                    .or_default()
                    .push("generated module sql_types".into());
                if section.rust_enums && section.types.iter().any(|t| t.variants.is_some()) {
                    items
                        .entry("rust_types".into())
                        .or_default()
                        .push("generated module rust_types".into());
                }
            }
            if section.schema == ObjectName::PUBLIC {
                for (name, what) in &modules {
                    items.entry(name.clone()).or_default().push(what.clone());
                }
            }
            if let Some((name, items)) = items.into_iter().find(|(_, v)| v.len() > 1) {
                return Err(SchemaRsError::ModuleNameClash { name, items });
            }
        }
        let mut out = String::from(HEADER);
        let mut max_columns = 0;
        for section in &sections {
            max_columns = max_columns.max(section.max_columns);
            out.push('\n');
            if section.schema == ObjectName::PUBLIC {
                section.write(&mut out, 0);
            } else {
                let _ = writeln!(
                    out,
                    "pub mod {} {{",
                    rust_name(section.schema, Kind::Schema, None)
                );
                section.write(&mut out, 1);
                out.push_str("}\n");
            }
        }
        Ok(SchemaRs {
            source: out,
            max_columns,
            column_feature: ColumnCountFeature::for_columns(max_columns),
        })
    }
}

fn is_hidden(table: &str) -> bool {
    table.starts_with("__")
}

// ---------------------------------------------------------------------------------------------------------------
// Names

#[derive(Clone, Copy)]
enum Kind {
    Schema,
    Table,
    Column,
    Type,
    Variant,
}

impl Kind {
    fn digit_prefix(self) -> &'static str {
        match self {
            Self::Schema => "_",
            Self::Table => "table_",
            Self::Column => "column_",
            Self::Type => "Type",
            Self::Variant => "Variant",
        }
    }
}

const KEYWORDS: &[&str] = &[
    "_", "abstract", "as", "async", "await", "become", "box", "break", "const", "continue",
    "crate", "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "Self", "self", "static", "struct", "super", "trait", "true", "try", "type",
    "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Diesel's `is_reserved_name`: not parseable as a `syn::Ident`, or a name `table!` uses itself.
fn is_reserved(name: &str) -> bool {
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && !KEYWORDS.contains(&name);
    !valid
        || ["table", "columns", "is_nullable"].contains(&name)
        || (name.starts_with("__") && !name.ends_with('_'))
}

/// Diesel's `replace_unmappable_chars`: runs of characters outside `[A-Za-z0-9_]` become one `_`.
fn replace_unmappable(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_unmappable = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            last_was_unmappable = false;
            out.push(c);
        } else {
            if !last_was_unmappable {
                out.push('_');
            }
            last_was_unmappable = true;
        }
    }
    out
}

fn make_valid(name: String, kind: Kind) -> String {
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("{}{name}", kind.digit_prefix())
    } else if is_reserved(&name) {
        format!("{name}_")
    } else {
        name
    }
}

/// Names that `diesel::table!` (2.4) defines in the table module, next to the columns: a local `q` in the
/// `IntoUpdateTarget` impl, `star`, the `diesel` import, `dsl`, `all_columns` and the type aliases.
const TABLE_MACRO_NAMES: &[&str] = &[
    "q",
    "star",
    "diesel",
    "dsl",
    "all_columns",
    "SqlType",
    "AllColumns",
    "BoxedQuery",
    "BoxedCloneQuery",
];

/// Diesel's `rust_name_for_sql_name`; `table` is the Rust name of the table a column belongs to.
fn rust_name(sql: &str, kind: Kind, table: Option<&str>) -> String {
    let name = make_valid(replace_unmappable(sql), kind);
    if Some(name.as_str()) == table {
        format!("{name}_")
    } else {
        name
    }
}

/// `heck::ToUpperCamelCase`, which Diesel uses for type and variant names.
fn pascal_case(s: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Boundary,
        Lower,
        Upper,
    }
    let mut words: Vec<&str> = Vec::new();
    for word in s.split(|c: char| !c.is_alphanumeric()) {
        let mut chars = word.char_indices().peekable();
        let mut init = 0;
        let mut mode = Mode::Boundary;
        while let Some((i, c)) = chars.next() {
            let Some(&(next_i, next)) = chars.peek() else {
                words.push(&word[init..]);
                break;
            };
            let next_mode = if c.is_lowercase() {
                Mode::Lower
            } else if c.is_uppercase() {
                Mode::Upper
            } else {
                mode
            };
            if next_mode == Mode::Lower && next.is_uppercase() {
                words.push(&word[init..next_i]);
                init = next_i;
                mode = Mode::Boundary;
            } else if mode == Mode::Upper && c.is_uppercase() && next.is_lowercase() {
                words.push(&word[init..i]);
                init = i;
                mode = Mode::Boundary;
            } else {
                mode = next_mode;
            }
        }
    }
    let mut out = String::new();
    for word in words {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            let rest: Vec<char> = chars.collect();
            for (i, c) in rest.iter().enumerate() {
                if *c == 'Σ' && i + 1 == rest.len() {
                    out.push('ς');
                } else {
                    out.extend(c.to_lowercase());
                }
            }
        }
    }
    out
}

/// Diesel's `escape_rust_string`, except that backslashes and control characters (which it leaves unescaped, so the
/// literal means something else) get a regular escaped literal.
fn rust_str(s: &str) -> String {
    // Bidirectional controls are denied inside literals by rustc (`text_direction_codepoint_in_literal`).
    let unsafe_char = |c: char| {
        c == '\\'
            || c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if s.chars().any(unsafe_char) {
        let mut out = String::from("\"");
        for c in s.chars() {
            if unsafe_char(c) || c == '"' {
                // `escape_default` writes `\u{..}` for non-ASCII characters and `\n`, `\\`, `\"` and so on.
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
        }
        out.push('"');
        return out;
    }
    let quotes = s.matches('"').count();
    if quotes == 0 {
        return format!("\"{s}\"");
    }
    let hashes = "#".repeat(s.matches('#').count() + 1);
    format!("r{hashes}\"{s}\"{hashes}")
}

// ---------------------------------------------------------------------------------------------------------------
// Types

/// What `diesel print-schema` does not generate a `SqlType` for (`pg_diesel_types`).
const DIESEL_TYPES: &[&str] = &[
    "Cidr",
    "Citext",
    "Inet",
    "Jsonb",
    "MacAddr",
    "MacAddr8",
    "Money",
    "Oid",
    "Range",
    "Timestamptz",
    "Uuid",
    "Json",
    "PgLsn",
    "Record",
    "Interval",
    "Int4range",
    "Int8range",
    "Daterange",
    "Numrange",
    "Tsrange",
    "Tstzrange",
    "Int4multirange",
    "Int8multirange",
    "Datemultirange",
    "Nummultirange",
    "Tsmultirange",
    "Tstzmultirange",
    "SmallSerial",
    "BigSerial",
    "Serial",
    "Bytea",
    "Bpchar",
    "Macaddr",
    "Macaddr8",
    "Bool",
    "Integer",
    "SmallInt",
    "BigInt",
    "Binary",
    "Text",
    "Double",
    "Float",
    "Numeric",
    "Timestamp",
    "Date",
    "Time",
    "Float4",
    "Smallint",
    "Int2",
    "Int4",
    "Int8",
    "Bigint",
    "Float8",
    "Decimal",
    "VarChar",
    "Varchar",
    "Char",
    "Tinytext",
    "Mediumtext",
    "Longtext",
    "Tinyblob",
    "Blob",
    "Mediumblob",
    "Longblob",
    "Varbinary",
    "Bit",
];

/// Every non-composite type of `pg_catalog` (PostgreSQL 16), whose schema print-schema reports when Diesel has no SQL
/// type for it.
const PG_CATALOG_TYPES: &[&str] = &[
    "aclitem",
    "any",
    "anyarray",
    "anycompatible",
    "anycompatiblearray",
    "anycompatiblemultirange",
    "anycompatiblenonarray",
    "anycompatiblerange",
    "anyelement",
    "anyenum",
    "anymultirange",
    "anynonarray",
    "anyrange",
    "bit",
    "bool",
    "box",
    "bpchar",
    "bytea",
    "char",
    "cid",
    "cidr",
    "circle",
    "cstring",
    "date",
    "datemultirange",
    "daterange",
    "event_trigger",
    "fdw_handler",
    "gtsvector",
    "index_am_handler",
    "inet",
    "int2",
    "int2vector",
    "int4",
    "int4multirange",
    "int4range",
    "int8",
    "int8multirange",
    "int8range",
    "internal",
    "interval",
    "json",
    "jsonb",
    "jsonpath",
    "language_handler",
    "line",
    "lseg",
    "macaddr",
    "macaddr8",
    "money",
    "name",
    "numeric",
    "nummultirange",
    "numrange",
    "oid",
    "oidvector",
    "path",
    "pg_brin_bloom_summary",
    "pg_brin_minmax_multi_summary",
    "pg_ddl_command",
    "pg_dependencies",
    "pg_lsn",
    "pg_mcv_list",
    "pg_ndistinct",
    "pg_node_tree",
    "pg_snapshot",
    "point",
    "polygon",
    "record",
    "refcursor",
    "regclass",
    "regcollation",
    "regconfig",
    "regdictionary",
    "regnamespace",
    "regoper",
    "regoperator",
    "regproc",
    "regprocedure",
    "regrole",
    "regtype",
    "table_am_handler",
    "text",
    "tid",
    "time",
    "timestamp",
    "timestamptz",
    "timetz",
    "trigger",
    "tsm_handler",
    "tsmultirange",
    "tsquery",
    "tsrange",
    "tstzmultirange",
    "tstzrange",
    "tsvector",
    "txid_snapshot",
    "unknown",
    "uuid",
    "varbit",
    "varchar",
    "void",
    "xid",
    "xid8",
    "xml",
];

/// `format_type()` spellings that `information_schema` reports under another `udt_name`.
const TYPE_ALIASES: &[(&str, &str)] = &[
    ("smallint", "int2"),
    ("integer", "int4"),
    ("int", "int4"),
    ("bigint", "int8"),
    ("real", "float4"),
    ("double precision", "float8"),
    ("boolean", "bool"),
    ("character varying", "varchar"),
    ("character", "bpchar"),
    ("char", "bpchar"),
    ("decimal", "numeric"),
    ("timestamp without time zone", "timestamp"),
    ("timestamp with time zone", "timestamptz"),
    ("time without time zone", "time"),
    ("time with time zone", "timetz"),
    ("bit varying", "varbit"),
];

struct Ty {
    /// Schema of the PostgreSQL type, `None` for `public`.
    schema: Option<String>,
    sql_name: String,
    rust_name: String,
    is_array: bool,
    nullable: bool,
    max_length: Option<u32>,
}

fn qualify(schema: Option<&str>, name: &str) -> String {
    schema.map_or_else(|| name.to_owned(), |s| format!("{s}.{name}"))
}

impl CustomType {
    fn qualified(&self) -> String {
        qualify(self.schema.as_deref(), &self.sql_name)
    }
}

impl Ty {
    fn is_custom(&self) -> bool {
        !DIESEL_TYPES.contains(&self.rust_name.as_str())
    }

    fn render(&self) -> String {
        let mut s = self.rust_name.clone();
        if self.is_array {
            s = format!("Array<Nullable<{s}>>");
        }
        if self.nullable {
            s = format!("Nullable<{s}>");
        }
        s
    }

    fn qualified(&self) -> String {
        qualify(self.schema.as_deref(), &self.sql_name)
    }
}

/// A custom type read from its SQL: `[schema.]name[(modifiers)][[]]`, with the length print-schema would report.
struct Custom {
    schema: Option<String>,
    name: String,
    is_array: bool,
    max_length: Option<u32>,
}

fn parse_custom(sql: &str) -> Option<Custom> {
    let mut rest = sql.trim();
    let mut is_array = false;
    while rest.ends_with(']') {
        rest = rest[..rest.rfind('[')?].trim_end();
        is_array = true;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut chars = rest.chars().peekable();
    let mut current = String::new();
    let mut quoted_part = false;
    let mut modifier: Option<String> = None;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted_part = true;
                loop {
                    match chars.next()? {
                        '"' if chars.peek() == Some(&'"') => {
                            chars.next();
                            current.push('"');
                        }
                        '"' => break,
                        other => current.push(other),
                    }
                }
            }
            '.' => parts.push(std::mem::take(&mut current)),
            '(' => {
                // Modifiers can sit inside the name: `timestamp(3) with time zone`.
                let mut text = String::new();
                loop {
                    match chars.next()? {
                        ')' => break,
                        other => text.push(other),
                    }
                }
                modifier = Some(text);
            }
            other => current.extend(other.to_lowercase()),
        }
    }
    parts.push(current);
    let name = parts.pop().filter(|n| !n.is_empty())?;
    let schema = match parts.as_slice() {
        [] => None,
        [schema] if !schema.is_empty() => Some(schema.clone()),
        _ => return None,
    };
    // `character` and `char` (and `bit`) without a length mean length 1; the `bpchar` udt without one is unlimited.
    let mut one_by_default = name == "bit";
    let name = match (&schema, quoted_part) {
        (None, false) => {
            let spaced = name.split_whitespace().collect::<Vec<_>>().join(" ");
            one_by_default |= spaced == "character" || spaced == "char";
            TYPE_ALIASES
                .iter()
                .find(|(alias, _)| *alias == spaced)
                .map_or(spaced, |(_, udt)| (*udt).to_owned())
        }
        _ => name,
    };
    let length = modifier.and_then(|m| {
        m.split(',')
            .next()
            .and_then(|n| n.trim().parse::<u32>().ok())
    });
    let max_length = match name.as_str() {
        "bpchar" | "bit" if one_by_default => Some(length.unwrap_or(1)),
        "bpchar" | "bit" | "varchar" | "varbit" => length,
        _ => None,
    };
    Some(Custom {
        schema,
        name,
        is_array,
        max_length: if is_array { None } else { max_length },
    })
}

fn column_ty(table: &Table, column: &Column, in_pk: bool) -> Result<Ty, SchemaRsError> {
    let mut base = &column.ty;
    let mut is_array = false;
    while let SqlType::Array(inner) = base {
        is_array = true;
        base = inner;
    }
    let simple = |name: &str| (None, name.to_owned());
    let mut max_length = None;
    let (schema, sql_name) = match base {
        SqlType::SmallInt => simple("int2"),
        SqlType::Integer => simple("int4"),
        SqlType::BigInt => simple("int8"),
        SqlType::Numeric { .. } => simple("numeric"),
        SqlType::Real => simple("float4"),
        SqlType::DoublePrecision => simple("float8"),
        SqlType::Boolean => simple("bool"),
        SqlType::Text => simple("text"),
        SqlType::Varchar(n) => {
            max_length = *n;
            simple("varchar")
        }
        SqlType::Char(n) => {
            max_length = Some(n.unwrap_or(1));
            simple("bpchar")
        }
        SqlType::Uuid => simple("uuid"),
        SqlType::Date => simple("date"),
        SqlType::Time { with_time_zone, .. } => {
            simple(if *with_time_zone { "timetz" } else { "time" })
        }
        SqlType::Timestamp { with_time_zone, .. } => simple(if *with_time_zone {
            "timestamptz"
        } else {
            "timestamp"
        }),
        SqlType::Interval { .. } => simple("interval"),
        SqlType::Bytea => simple("bytea"),
        SqlType::Json => simple("json"),
        SqlType::Jsonb => simple("jsonb"),
        SqlType::Inet => simple("inet"),
        SqlType::Cidr => simple("cidr"),
        SqlType::Enum(name) => (Some(name.schema.clone()), name.name.clone()),
        SqlType::Custom(sql) => {
            let custom = parse_custom(sql).ok_or_else(|| SchemaRsError::UnparsableType {
                table: table.name.clone(),
                column: column.name.clone(),
                sql: sql.clone(),
            })?;
            is_array |= custom.is_array;
            max_length = custom.max_length;
            (custom.schema, custom.name)
        }
        _ => {
            return Err(SchemaRsError::UnparsableType {
                table: table.name.clone(),
                column: column.name.clone(),
                sql: base.to_string(),
            });
        }
    };
    let schema = match schema {
        None if PG_CATALOG_TYPES.contains(&sql_name.as_str()) => Some("pg_catalog".to_owned()),
        other => other.filter(|s| s != ObjectName::PUBLIC),
    };
    Ok(Ty {
        schema,
        rust_name: make_valid(pascal_case(&sql_name), Kind::Type),
        sql_name,
        is_array,
        nullable: !(column.not_null || in_pk),
        // information_schema reports no length for arrays.
        max_length: if is_array { None } else { max_length },
    })
}

// ---------------------------------------------------------------------------------------------------------------
// One schema

struct Col {
    sql: String,
    rust: String,
    ty: Ty,
}

struct Tbl<'a> {
    table: &'a Table,
    rust: String,
    columns: Vec<Col>,
    /// Rust names of the primary key columns.
    pk: Vec<String>,
}

struct Variant {
    label: String,
    rust: String,
}

struct CustomType {
    sql_name: String,
    schema: Option<String>,
    rust_name: String,
    variants: Option<Vec<Variant>>,
}

struct Section<'a> {
    schema: &'a str,
    tables: Vec<Tbl<'a>>,
    types: Vec<CustomType>,
    /// `(child, parent, child column)` in print-schema's order.
    joinables: Vec<(String, String, String)>,
    max_columns: usize,
    rust_enums: bool,
}

impl<'a> Section<'a> {
    fn build(
        model: &'a Model,
        schema: &'a str,
        options: &SchemaRsOptions,
    ) -> Result<Option<Self>, SchemaRsError> {
        let mut sources: Vec<&Table> = model
            .tables
            .iter()
            .filter(|t| t.name.schema == schema && !is_hidden(&t.name.name))
            .collect();
        if sources.is_empty() {
            return Ok(None);
        }
        sources.sort_by(|a, b| a.name.name.cmp(&b.name.name));

        let mut tables = Vec::with_capacity(sources.len());
        for table in sources {
            let pk = table
                .primary_key
                .as_ref()
                .filter(|k| !k.columns.is_empty())
                .ok_or_else(|| SchemaRsError::NoPrimaryKey(table.name.clone()))?;
            let table_rust = rust_name(&table.name.name, Kind::Table, None);
            let mut pk_rust = Vec::new();
            for name in &pk.columns {
                if table.find_column(name).is_none() {
                    return Err(SchemaRsError::UnknownColumn {
                        table: table.name.clone(),
                        column: name.clone(),
                    });
                }
                pk_rust.push(rust_name(name, Kind::Column, Some(&table_rust)));
            }
            let columns = table
                .columns
                .iter()
                .map(|c| {
                    if let SqlType::Enum(name) = base_type(&c.ty)
                        && model.find_enum(name).is_none()
                    {
                        return Err(SchemaRsError::UnknownEnum {
                            table: table.name.clone(),
                            column: c.name.clone(),
                            enum_name: name.clone(),
                        });
                    }
                    Ok(Col {
                        sql: c.name.clone(),
                        rust: rust_name(&c.name, Kind::Column, Some(&table_rust)),
                        ty: column_ty(table, c, pk.columns.contains(&c.name))?,
                    })
                })
                .collect::<Result<Vec<_>, SchemaRsError>>()?;
            if columns.len() > MAX_COLUMNS {
                return Err(SchemaRsError::TooManyColumns {
                    table: table.name.clone(),
                    columns: columns.len(),
                });
            }
            if table_rust == "_" {
                return Err(SchemaRsError::InvalidName {
                    kind: "table",
                    name: table.name.name.clone(),
                    reason: "it maps to no Rust identifier",
                });
            }
            check_column_names(table, &columns)?;
            tables.push(Tbl {
                table,
                rust: table_rust,
                columns,
                pk: pk_rust,
            });
        }

        let mut by_rust: BTreeMap<&str, Vec<&Tbl<'_>>> = BTreeMap::new();
        for t in &tables {
            by_rust.entry(&t.rust).or_default().push(t);
        }
        if let Some((rust, clash)) = by_rust.iter().find(|(_, v)| v.len() > 1) {
            return Err(SchemaRsError::TableNameClash {
                tables: clash.iter().map(|t| t.table.name.clone()).collect(),
                rust_name: (*rust).to_owned(),
            });
        }

        let max_columns = tables.iter().map(|t| t.columns.len()).max().unwrap_or(0);
        let types = custom_types(model, &tables, options.rust_enums)?;
        check_imports(&tables)?;
        let joinables = joinables(&tables);
        Ok(Some(Self {
            schema,
            tables,
            types,
            joinables,
            max_columns,
            rust_enums: options.rust_enums,
        }))
    }

    fn write(&self, out: &mut String, depth: usize) {
        let mut w = Writer { out, depth };
        if !self.types.is_empty() {
            self.write_types(&mut w);
        }
        for (i, table) in self.tables.iter().enumerate() {
            if i != 0 {
                w.blank();
            }
            self.write_table(&mut w, table);
        }
        if !self.joinables.is_empty() {
            w.blank();
            for (child, parent, column) in &self.joinables {
                w.line(&format!(
                    "diesel::joinable!({child} -> {parent} ({column}));"
                ));
            }
        }
        if self.tables.len() >= 2 {
            w.blank();
            let names: Vec<&str> = self.tables.iter().map(|t| t.rust.as_str()).collect();
            let joined = names.join(", ");
            let head = "diesel::allow_tables_to_appear_in_same_query!(";
            // rustfmt formats the call like a function call: one line when it fits in 100 columns (the
            // trailing comma is allowed to stick out), one name per line otherwise.
            if w.indent() + head.len() + joined.len() + 2 <= 100 {
                w.line(&format!("{head}{joined},);"));
            } else {
                w.line(head);
                w.depth += 1;
                // rustfmt packs the items on shared lines when all of them are short (at most 10 characters).
                if names.iter().all(|n| n.chars().count() <= 10) {
                    let mut line = String::new();
                    for name in names {
                        if !line.is_empty() && w.indent() + line.len() + 2 + name.len() + 1 > 100 {
                            w.line(&format!("{line},"));
                            line.clear();
                        }
                        if !line.is_empty() {
                            line.push_str(", ");
                        }
                        line.push_str(name);
                    }
                    w.line(&format!("{line},"));
                } else {
                    for name in names {
                        w.line(&format!("{name},"));
                    }
                }
                w.depth -= 1;
                w.line(");");
            }
        }
    }

    fn write_types(&self, w: &mut Writer<'_>) {
        w.line("pub mod sql_types {");
        w.depth += 1;
        for (i, ty) in self.types.iter().enumerate() {
            if i != 0 {
                w.blank();
            }
            w.line("#[derive(diesel::sql_types::SqlType)]");
            let name = format!("name = {}", rust_str(&ty.sql_name));
            let mut items = vec![name];
            if let Some(schema) = &ty.schema {
                items.push(format!("schema = {}", rust_str(schema)));
            }
            w.attr_list("#[diesel(postgres_type(", "))]", &items, items.len() > 1);
            if ty.variants.is_some() {
                w.line("#[diesel(enum_type)]");
            }
            w.line(&format!("pub struct {};", ty.rust_name));
        }
        w.depth -= 1;
        w.line("}");
        w.blank();

        let enums: Vec<&CustomType> = self.types.iter().filter(|t| t.variants.is_some()).collect();
        if !self.rust_enums || enums.is_empty() {
            return;
        }
        w.line("pub mod rust_types {");
        w.depth += 1;
        for (i, ty) in enums.iter().enumerate() {
            if i != 0 {
                w.blank();
            }
            w.line("#[derive(Clone, Copy, Debug, Eq, PartialEq, diesel::types::Enum)]");
            w.line(&format!(
                "#[diesel(sql_type = super::sql_types::{})]",
                ty.rust_name
            ));
            w.line(&format!("pub enum {} {{", ty.rust_name));
            w.depth += 1;
            for variant in ty.variants.iter().flatten() {
                w.attr_list(
                    "#[diesel(",
                    ")]",
                    &[format!("rename = {}", rust_str(&variant.label))],
                    false,
                );
                w.line(&format!("{},", variant.rust));
            }
            w.depth -= 1;
            w.line("}");
        }
        w.depth -= 1;
        w.line("}");
        w.blank();
    }

    fn write_table(&self, w: &mut Writer<'_>, table: &Tbl<'_>) {
        w.line("diesel::table! {");
        w.depth += 1;
        let mut imported: Vec<&str> = Vec::new();
        for column in &table.columns {
            if column.ty.is_custom() && !imported.contains(&column.ty.rust_name.as_str()) {
                if imported.is_empty() {
                    w.line("use diesel::sql_types::*;");
                }
                w.line(&format!("use super::sql_types::{};", column.ty.rust_name));
                imported.push(&column.ty.rust_name);
            }
        }
        if !imported.is_empty() {
            w.blank();
        }
        if table.rust != table.table.name.name {
            w.line(&format!(
                "#[sql_name = {}]",
                rust_str(&table.table.name.name)
            ));
        }
        let qualified = if self.schema == ObjectName::PUBLIC {
            table.rust.clone()
        } else {
            format!(
                "{}.{}",
                rust_name(self.schema, Kind::Schema, None),
                table.rust
            )
        };
        w.line(&format!("{qualified} ({}) {{", table.pk.join(", ")));
        w.depth += 1;
        for column in &table.columns {
            if column.rust != column.sql {
                w.line(&format!("#[sql_name = {}]", rust_str(&column.sql)));
            }
            if let Some(n) = column.ty.max_length {
                w.line(&format!("#[max_length = {n}]"));
            }
            w.line(&format!("{} -> {},", column.rust, column.ty.render()));
        }
        w.depth -= 1;
        w.line("}");
        w.depth -= 1;
        w.line("}");
    }
}

struct Writer<'a> {
    out: &'a mut String,
    depth: usize,
}

impl Writer<'_> {
    fn indent(&self) -> usize {
        self.depth * 4
    }

    fn blank(&mut self) {
        self.out.push('\n');
    }

    fn line(&mut self, text: &str) {
        for _ in 0..self.depth {
            self.out.push_str("    ");
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// `open item, item close` on one line when `rustfmt` would keep it there, one item per line otherwise.
    /// `limit_items` is rustfmt's 70-column limit on the list of an attribute with several items.
    fn attr_list(&mut self, open: &str, close: &str, items: &[String], limit_items: bool) {
        let joined = items.join(", ");
        let line_len =
            self.indent() + open.chars().count() + joined.chars().count() + close.chars().count();
        if line_len <= 99 && (!limit_items || joined.chars().count() <= 70) {
            self.line(&format!("{open}{joined}{close}"));
            return;
        }
        self.line(open);
        self.depth += 1;
        for (i, item) in items.iter().enumerate() {
            self.line(&format!(
                "{item}{}",
                if i + 1 == items.len() { "" } else { "," }
            ));
        }
        self.depth -= 1;
        self.line(close);
    }
}

/// A column is a unit struct in the table's module, where the types its columns use are imported by name.
fn check_imports(tables: &[Tbl<'_>]) -> Result<(), SchemaRsError> {
    for table in tables {
        let used: HashSet<&str> = table
            .columns
            .iter()
            .map(|c| c.ty.rust_name.as_str())
            .collect();
        if let Some(c) = table
            .columns
            .iter()
            .find(|c| used.contains(c.rust.as_str()))
        {
            return Err(SchemaRsError::ColumnNameClash {
                table: table.table.name.clone(),
                columns: vec![c.sql.clone()],
                reason: format!("`{}` is also the SQL type of a column of the table", c.rust),
            });
        }
    }
    Ok(())
}

fn check_column_names(table: &Table, columns: &[Col]) -> Result<(), SchemaRsError> {
    let clash = |columns: Vec<String>, reason: String| SchemaRsError::ColumnNameClash {
        table: table.name.clone(),
        columns,
        reason,
    };
    let mut seen: HashMap<&str, &str> = HashMap::new();
    for c in columns {
        if c.rust == "_" {
            return Err(SchemaRsError::InvalidName {
                kind: "column",
                name: c.sql.clone(),
                reason: "it maps to no Rust identifier",
            });
        }
        if TABLE_MACRO_NAMES.contains(&c.rust.as_str()) {
            return Err(clash(
                vec![c.sql.clone()],
                format!("`{}` is used by `diesel::table!` itself", c.rust),
            ));
        }
        if let Some(first) = seen.insert(&c.rust, &c.sql) {
            return Err(clash(
                vec![first.to_owned(), c.sql.clone()],
                format!("both become `{}`", c.rust),
            ));
        }
    }
    Ok(())
}

fn base_type(ty: &SqlType) -> &SqlType {
    let mut current = ty;
    while let SqlType::Array(inner) = current {
        current = inner;
    }
    current
}

fn custom_types(
    model: &Model,
    tables: &[Tbl<'_>],
    rust_enums: bool,
) -> Result<Vec<CustomType>, SchemaRsError> {
    let mut found: BTreeMap<String, CustomType> = BTreeMap::new();
    for ty in tables
        .iter()
        .flat_map(|t| &t.columns)
        .map(|c| &c.ty)
        .filter(|t| t.is_custom())
    {
        if let Some(previous) = found.get(&ty.rust_name) {
            if previous.sql_name != ty.sql_name || previous.schema != ty.schema {
                return Err(SchemaRsError::TypeNameCollision {
                    rust_name: ty.rust_name.clone(),
                    first: previous.qualified(),
                    second: ty.qualified(),
                });
            }
            continue;
        }
        if ty.rust_name == "_" || !ty.rust_name.is_ascii() {
            return Err(SchemaRsError::InvalidName {
                kind: "type",
                name: ty.sql_name.clone(),
                reason: "it maps to no ASCII Rust identifier, which diesel's derive(SqlType) needs",
            });
        }
        let enum_name = ObjectName::new(
            ty.schema
                .clone()
                .unwrap_or_else(|| ObjectName::PUBLIC.to_owned()),
            ty.sql_name.clone(),
        );
        // An enum without labels is not an enum for print-schema either (it finds no variants).
        let variants = model
            .find_enum(&enum_name)
            .filter(|e| !e.values.is_empty())
            .map(|e| variants_of(e, rust_enums))
            .transpose()?;
        found.insert(
            ty.rust_name.clone(),
            CustomType {
                sql_name: ty.sql_name.clone(),
                schema: ty.schema.clone(),
                rust_name: ty.rust_name.clone(),
                variants,
            },
        );
    }
    Ok(found.into_values().collect())
}

fn variants_of(e: &Enum, check: bool) -> Result<Vec<Variant>, SchemaRsError> {
    let mut seen: HashSet<String> = HashSet::new();
    e.values
        .iter()
        .map(|label| {
            let rust = make_valid(pascal_case(label), Kind::Variant);
            if check && rust == "_" {
                return Err(SchemaRsError::InvalidName {
                    kind: "enum variant",
                    name: label.clone(),
                    reason: "it maps to no Rust identifier",
                });
            }
            if check && !seen.insert(rust.clone()) {
                return Err(SchemaRsError::DuplicateVariant {
                    enum_name: e.name.clone(),
                    variant: rust,
                });
            }
            Ok(Variant {
                label: label.clone(),
                rust,
            })
        })
        .collect()
}

/// `joinable!` as print-schema decides it: a foreign key of one column to the single-column primary key of another
/// table of the same schema, when it is the only foreign key between the two tables in either direction.
fn joinables(tables: &[Tbl<'_>]) -> Vec<(String, String, String)> {
    let by_name: HashMap<&str, &Tbl<'_>> = tables
        .iter()
        .map(|t| (t.table.name.name.as_str(), t))
        .collect();
    // Foreign keys between two tables of the schema, grouped per (child, parent) as diesel's SQL does.
    let mut groups: BTreeMap<(&str, &str), Vec<&ForeignKey>> = BTreeMap::new();
    for table in tables {
        for fk in &table.table.foreign_keys {
            if fk.references.schema == table.table.name.schema
                && by_name.contains_key(fk.references.name.as_str())
            {
                groups
                    .entry((table.table.name.name.as_str(), fk.references.name.as_str()))
                    .or_default()
                    .push(fk);
            }
        }
    }
    let mut out = Vec::new();
    for (&(child, parent), fks) in &groups {
        let [fk] = fks.as_slice() else { continue };
        if child == parent || groups.contains_key(&(parent, child)) {
            continue;
        }
        let (Some(child_t), Some(parent_t)) = (by_name.get(child), by_name.get(parent)) else {
            continue;
        };
        let ([column], [referenced]) = (fk.columns.as_slice(), fk.referenced_columns.as_slice())
        else {
            continue;
        };
        let parent_pk = parent_t
            .table
            .primary_key
            .as_ref()
            .map(|k| k.columns.as_slice());
        if parent_pk != Some(std::slice::from_ref(referenced)) {
            continue;
        }
        let rust_column = child_t
            .columns
            .iter()
            .find(|c| &c.sql == column)
            .map_or_else(
                || rust_name(column, Kind::Column, Some(&child_t.rust)),
                |c| c.rust.clone(),
            );
        out.push((child_t.rust.clone(), parent_t.rust.clone(), rust_column));
    }
    out
}
