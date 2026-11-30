//! The snapshot: our own versioned, deterministic JSON picture of a [`Model`], written next to every migration.
//!
//! `generate` diffs the schema in Rust against the last snapshot, so a snapshot must be byte-for-byte reproducible
//! (stable order, no timestamps, no machine data) and must say exactly what it normalized. The format, the id rule
//! and the SQL normalization guarantees are documented in `docs/snapshot.md`.
//!
//! ```
//! use diesel_kit::{schema, snapshot::Snapshot};
//!
//! let model = schema! {
//!     table users {
//!         id: uuid().primary_key().default_sql("gen_random_uuid()"),
//!         email: text().not_null(),
//!         check("users_email_check", "(email <> '')"),
//!     }
//! };
//! let first = Snapshot::new(&model, None)?;
//! let json = first.to_json()?;
//! let again = Snapshot::from_json(&json)?;
//! assert_eq!(first, again); // lossless
//!
//! // The next migration's snapshot points at this one.
//! let second = Snapshot::new(&model, Some(first.id.clone()))?;
//! assert_eq!(second.prev_id.as_deref(), Some(first.id.as_str()));
//! # Ok::<(), diesel_kit::snapshot::SnapshotError>(())
//! ```

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{
    Check, Column, DefaultValue, Deferral, Enum, ForeignKey, IdentityKind, Index, IndexColumn,
    IndexKey, IndexMethod, Literal, Model, NullsOrder, ObjectName, PrimaryKey, ReferentialAction,
    Sequence, SortOrder, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};
use crate::sqlnorm;

/// The file name of a snapshot inside its migration folder (`migrations/<name>/snapshot.json`).
pub const SNAPSHOT_FILE_NAME: &str = "snapshot.json";

/// The format version this build writes. Reading accepts every version in [`SUPPORTED_VERSIONS`].
pub const CURRENT_VERSION: u32 = 1;

/// Versions the reader understands (it upgrades older ones to the current model when there are any).
pub const SUPPORTED_VERSIONS: &[u32] = &[1];

/// What went wrong with a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotErrorKind {
    /// The file could not be read or written.
    Io(String),
    /// Not JSON, or JSON of the wrong shape (missing or unknown field, wrong type, unknown enum value).
    Malformed(String),
    /// The `version` is not one this build reads.
    UnsupportedVersion(u64),
    /// `id` or `prev_id` is not what the format requires (64 lowercase hex digits; `id` must match the content).
    BadId(String),
    /// An SQL expression could not be normalized (unterminated string, quote or comment).
    InvalidSql(String),
}

/// An error reading, writing or building a snapshot. Names the file (when there is one) and the JSON path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotError {
    /// The file involved, when the operation was on a file.
    pub file: Option<PathBuf>,
    /// Where in the document, such as `schema.tables[3].checks[0].expression`.
    pub json_path: Option<String>,
    /// What happened.
    pub kind: SnapshotErrorKind,
}

impl SnapshotError {
    fn new(json_path: impl Into<Option<String>>, kind: SnapshotErrorKind) -> Self {
        Self {
            file: None,
            json_path: json_path.into(),
            kind,
        }
    }

    fn in_file(mut self, file: &Path) -> Self {
        self.file = Some(file.to_path_buf());
        self
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}: ", file.display())?;
        }
        if let Some(path) = &self.json_path {
            write!(f, "at `{path}`: ")?;
        }
        match &self.kind {
            SnapshotErrorKind::Io(m) => write!(f, "I/O error: {m}"),
            SnapshotErrorKind::Malformed(m) => write!(f, "malformed snapshot: {m}"),
            SnapshotErrorKind::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported snapshot version {v} (supported: {SUPPORTED_VERSIONS:?}); upgrade diesel-kit"
                )
            }
            SnapshotErrorKind::BadId(m) => write!(f, "invalid id: {m}"),
            SnapshotErrorKind::InvalidSql(m) => write!(f, "invalid SQL expression: {m}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// A snapshot: the canonical form of a [`Model`] plus its identity in the migration chain.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
    /// SHA-256 (lowercase hex) of the parent id and the content; see `docs/snapshot.md`.
    pub id: String,
    /// The `id` of the previous snapshot, `None` for the first one.
    pub prev_id: Option<String>,
    /// The model in canonical form: SQL expressions normalized, unordered collections sorted.
    pub model: Model,
}

impl Snapshot {
    /// Builds the snapshot of `model` that follows `prev_id`: canonicalizes the model and computes the id.
    ///
    /// # Errors
    /// An SQL expression that cannot be lexed, or a `prev_id` that is not 64 lowercase hex digits.
    pub fn new(model: &Model, prev_id: Option<String>) -> Result<Self, SnapshotError> {
        if let Some(prev) = &prev_id {
            check_id_shape(prev, "prev_id")?;
        }
        let model = canonicalize(model)?;
        let id = content_id(prev_id.as_deref(), &SchemaDto::from(&model));
        Ok(Self { id, prev_id, model })
    }

    /// The snapshot as JSON: pretty-printed with two spaces, fixed key order, trailing newline.
    ///
    /// # Errors
    /// Never in practice (serialization of plain data); kept fallible so the format can grow.
    pub fn to_json(&self) -> Result<String, SnapshotError> {
        let doc = DocumentV1 {
            version: CURRENT_VERSION,
            id: self.id.clone(),
            prev_id: self.prev_id.clone(),
            schema: SchemaDto::from(&self.model),
        };
        let mut json = serde_json::to_string_pretty(&doc)
            .map_err(|e| SnapshotError::new(None, SnapshotErrorKind::Malformed(e.to_string())))?;
        json.push('\n');
        Ok(json)
    }

    /// Reads a snapshot from JSON, dispatching on its `version`.
    ///
    /// # Errors
    /// Malformed JSON or content (with the JSON path), an unknown version, or an `id` that does not match the
    /// content (a hand-edited file).
    pub fn from_json(json: &str) -> Result<Self, SnapshotError> {
        #[derive(Deserialize)]
        struct Peek {
            version: u64,
        }
        let json = json.strip_prefix('\u{feff}').unwrap_or(json);
        let peek: Peek = parse(json)?;
        match peek.version {
            1 => {
                let doc: DocumentV1 = parse(json)?;
                check_id_shape(&doc.id, "id")?;
                if let Some(prev) = &doc.prev_id {
                    check_id_shape(prev, "prev_id")?;
                }
                let expected = content_id(doc.prev_id.as_deref(), &doc.schema);
                if expected != doc.id {
                    return Err(SnapshotError::new(
                        "id".to_owned(),
                        SnapshotErrorKind::BadId(format!(
                            "does not match the content (expected {expected}); the file was edited by hand"
                        )),
                    ));
                }
                // Only the canonical writing is accepted (CRLF line ends tolerated, as `git` may produce them).
                let canonical = serde_json::to_string_pretty(&doc).map_err(|e| {
                    SnapshotError::new(None, SnapshotErrorKind::Malformed(e.to_string()))
                })?;
                if json.replace("\r\n", "\n") != format!("{canonical}\n") {
                    return Err(not_canonical());
                }
                // A valid id must not vouch for a non-canonical model either (unsorted, unnormalized SQL, ...).
                let model = Model::from(doc.schema);
                if canonicalize(&model)? != model {
                    return Err(not_canonical());
                }
                Ok(Self {
                    id: doc.id,
                    prev_id: doc.prev_id,
                    model,
                })
            }
            other => Err(SnapshotError::new(
                "version".to_owned(),
                SnapshotErrorKind::UnsupportedVersion(other),
            )),
        }
    }

    /// Reads the snapshot in `path`. Errors name the file.
    ///
    /// # Errors
    /// As [`Snapshot::from_json`], plus I/O errors.
    pub fn read(path: impl AsRef<Path>) -> Result<Self, SnapshotError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| {
            SnapshotError::new(None, SnapshotErrorKind::Io(e.to_string())).in_file(path)
        })?;
        Self::from_json(&text).map_err(|e| e.in_file(path))
    }

    /// Writes the snapshot to `path` (replacing the file).
    ///
    /// # Errors
    /// I/O errors, naming the file.
    pub fn write(&self, path: impl AsRef<Path>) -> Result<(), SnapshotError> {
        let path = path.as_ref();
        let json = self.to_json().map_err(|e| e.in_file(path))?;
        std::fs::write(path, json).map_err(|e| {
            SnapshotError::new(None, SnapshotErrorKind::Io(e.to_string())).in_file(path)
        })
    }
}

fn not_canonical() -> SnapshotError {
    SnapshotError::new(
        None,
        SnapshotErrorKind::Malformed(
            "the file is not in canonical form (key order, layout, ordering or SQL spelling); regenerate it instead of \
             editing it by hand"
                .to_owned(),
        ),
    )
}

fn parse<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, SnapshotError> {
    serde_path_to_error::deserialize(&mut serde_json::Deserializer::from_str(json)).map_err(|e| {
        let path = e.path().to_string();
        let path = (path != ".").then_some(path);
        SnapshotError::new(path, SnapshotErrorKind::Malformed(e.inner().to_string()))
    })
}

fn check_id_shape(id: &str, field: &str) -> Result<(), SnapshotError> {
    if id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(SnapshotError::new(
            field.to_owned(),
            SnapshotErrorKind::BadId("expected 64 lowercase hex digits".to_owned()),
        ))
    }
}

/// `SHA-256("diesel-kit snapshot v1" NUL prev_id-or-empty NUL compact-JSON-of-schema)`.
fn content_id(prev_id: Option<&str>, schema: &SchemaDto) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"diesel-kit snapshot v1\0");
    hasher.update(prev_id.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    // Serializing plain data cannot fail; an empty input would only make a (still deterministic) different id.
    hasher.update(serde_json::to_vec(schema).unwrap_or_default());
    hasher
        .finalize()
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| char::from_digit(u32::from(n), 16).unwrap_or('0'))
        .collect()
}

// ---- canonical form ----------------------------------------------------------------------------------------------

/// Normalizes every SQL expression and sorts every collection whose order carries no meaning.
///
/// Kept in declaration order because the order is meaningful: columns of a table, columns of a key or index,
/// `INCLUDE` columns, enum labels.
fn canonicalize(model: &Model) -> Result<Model, SnapshotError> {
    let mut m = model.clone();
    m.schemas.sort();
    m.schemas.dedup();
    for e in &mut m.enums {
        e.renamed_from = None;
    }
    m.enums.sort_by(|a, b| a.name.cmp(&b.name));
    m.sequences.sort_by(|a, b| a.name.cmp(&b.name));
    m.tables.sort_by(|a, b| a.name.cmp(&b.name));
    m.objects.sort_by(|a, b| a.name.cmp(&b.name));
    for o in &mut m.objects {
        o.depends_on.sort();
        o.depends_on.dedup();
    }
    for (ti, t) in m.tables.iter_mut().enumerate() {
        let at = |rest: String| format!("schema.tables[{ti}].{rest}");
        t.renamed_from = None;
        t.uniques.sort_by(|a, b| a.name.cmp(&b.name));
        t.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        t.checks.sort_by(|a, b| a.name.cmp(&b.name));
        t.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));
        for (ci, c) in t.columns.iter_mut().enumerate() {
            c.renamed_from = None;
            if let Some(DefaultValue::Literal(l)) = &c.default {
                let sql = literal_sql(l).map_err(|m| {
                    SnapshotError::new(
                        at(format!("columns[{ci}].default")),
                        SnapshotErrorKind::InvalidSql(m),
                    )
                })?;
                c.default = Some(DefaultValue::Sql(sql));
            }
            c.ty = collapse_arrays(&c.ty);
            if let Some(DefaultValue::Sql(sql)) = &mut c.default {
                *sql = norm(sql, at(format!("columns[{ci}].default.sql")))?;
            }
            if let Some(sql) = &mut c.generated {
                *sql = norm(sql, at(format!("columns[{ci}].generated")))?;
            }
        }
        for (i, c) in t.checks.iter_mut().enumerate() {
            c.expression = norm(&c.expression, at(format!("checks[{i}].expression")))?;
        }
        for (i, ix) in t.indexes.iter_mut().enumerate() {
            ix.method = IndexMethod::from_name(&method_name(&ix.method));
            if let Some(w) = &mut ix.where_clause {
                *w = norm(w, at(format!("indexes[{i}].where")))?;
            }
            for (k, col) in ix.columns.iter_mut().enumerate() {
                if let IndexKey::Expression(sql) = &mut col.key {
                    *sql = norm(sql, at(format!("indexes[{i}].columns[{k}].key.expression")))?;
                }
            }
        }
    }
    Ok(m)
}

/// A typed literal as SQL text (`standard_conforming_strings` on: only `'` is escaped).
fn literal_sql(l: &Literal) -> Result<String, String> {
    Ok(match l {
        Literal::Bool(b) => b.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::Number(n) => {
            let t = n.trim();
            match t.to_ascii_lowercase().as_str() {
                "nan" => "'NaN'".to_owned(),
                "infinity" | "+infinity" => "'Infinity'".to_owned(),
                "-infinity" => "'-Infinity'".to_owned(),
                _ => t.to_owned(),
            }
        }
        Literal::Text(t) if t.contains('\0') => {
            return Err("a text literal cannot contain a NUL byte".to_owned());
        }
        Literal::Text(t) => format!("'{}'", t.replace('\'', "''")),
    })
}

/// PostgreSQL ignores array dimensions (`integer[][]` is `integer[]`), so nested arrays collapse to one.
fn collapse_arrays(t: &SqlType) -> SqlType {
    match t {
        SqlType::Array(inner) => {
            let mut element = &**inner;
            while let SqlType::Array(next) = element {
                element = next;
            }
            SqlType::Array(Box::new(element.clone()))
        }
        other => other.clone(),
    }
}

fn norm(sql: &str, path: String) -> Result<String, SnapshotError> {
    sqlnorm::normalize(sql)
        .map_err(|e| SnapshotError::new(path, SnapshotErrorKind::InvalidSql(e.0.to_owned())))
}

// ---- wire format v1 ----------------------------------------------------------------------------------------------
// Mirror types, on purpose: the file format must not change because a field of `model` does.

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentV1 {
    version: u32,
    id: String,
    prev_id: Option<String>,
    schema: SchemaDto,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaDto {
    schemas: Vec<String>,
    enums: Vec<EnumDto>,
    sequences: Vec<SequenceDto>,
    tables: Vec<TableDto>,
    objects: Vec<ObjectDto>,
}

/// A reference to a schema-qualified object.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NameDto {
    schema: String,
    name: String,
}

impl From<&ObjectName> for NameDto {
    fn from(n: &ObjectName) -> Self {
        Self {
            schema: n.schema.clone(),
            name: n.name.clone(),
        }
    }
}

impl From<NameDto> for ObjectName {
    fn from(n: NameDto) -> Self {
        Self::new(n.schema, n.name)
    }
}

/// Unit enums that are written as `snake_case` strings.
macro_rules! mirror {
    ($dto:ident <=> $model:ident { $($v:ident),+ $(,)? }) => {
        #[derive(Serialize, Deserialize, Clone, Copy)]
        #[serde(rename_all = "snake_case")]
        enum $dto { $($v),+ }
        impl From<$model> for $dto {
            fn from(m: $model) -> Self { match m { $($model::$v => Self::$v),+ } }
        }
        impl From<$dto> for $model {
            fn from(d: $dto) -> Self { match d { $($dto::$v => Self::$v),+ } }
        }
    };
}

mirror!(IdentityDto <=> IdentityKind { Always, ByDefault });
mirror!(ActionDto <=> ReferentialAction { NoAction, Restrict, Cascade, SetNull, SetDefault });
mirror!(DeferralDto <=> Deferral { InitiallyImmediate, InitiallyDeferred });
mirror!(NullsDto <=> NullsOrder { First, Last });
mirror!(SortDto <=> SortOrder { Asc, Desc });
mirror!(ObjectKindDto <=> SqlObjectKind { Function, Trigger, Policy, Grant, View, Extension, Other });

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes a reference
fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnumDto {
    schema: String,
    name: String,
    values: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SequenceDto {
    schema: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    increment: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_value: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_value: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    cycle: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectDto {
    schema: String,
    name: String,
    kind: ObjectKindDto,
    create: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drop: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<NameDto>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableDto {
    schema: String,
    name: String,
    columns: Vec<ColumnDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primary_key: Option<KeyDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    uniques: Vec<UniqueDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    indexes: Vec<IndexDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    checks: Vec<CheckDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    foreign_keys: Vec<ForeignKeyDto>,
    #[serde(default, skip_serializing_if = "is_false")]
    rls_enabled: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ColumnDto {
    name: String,
    #[serde(rename = "type")]
    ty: TypeDto,
    #[serde(default, skip_serializing_if = "is_false")]
    not_null: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<DefaultDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<IdentityDto>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum DefaultDto {
    Sql(String),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum TypeDto {
    SmallInt,
    Integer,
    BigInt,
    Numeric {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<i32>,
    },
    Real,
    DoublePrecision,
    Boolean,
    Text,
    Varchar(u32),
    VarcharUnbounded,
    Char(u32),
    CharDefault,
    Uuid,
    Date,
    Time {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false")]
        with_time_zone: bool,
    },
    Timestamp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false")]
        with_time_zone: bool,
    },
    Interval {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<u32>,
    },
    Bytea,
    Json,
    Jsonb,
    Inet,
    Cidr,
    Enum(NameDto),
    Custom(String),
    Array(Box<TypeDto>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyDto {
    name: String,
    columns: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UniqueDto {
    name: String,
    columns: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    nulls_not_distinct: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckDto {
    name: String,
    expression: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexDto {
    name: String,
    columns: Vec<IndexColumnDto>,
    #[serde(default, skip_serializing_if = "is_false")]
    unique: bool,
    /// Lowercase access method name (`btree`, `gin`, ...).
    method: String,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    where_clause: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    include: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum IndexKeyDto {
    Column(String),
    Expression(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexColumnDto {
    key: IndexKeyDto,
    order: SortDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nulls: Option<NullsDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opclass: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForeignKeyDto {
    name: String,
    columns: Vec<String>,
    references: NameDto,
    referenced_columns: Vec<String>,
    on_delete: ActionDto,
    on_update: ActionDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deferral: Option<DeferralDto>,
}

// ---- model -> wire -----------------------------------------------------------------------------------------------

impl From<&Model> for SchemaDto {
    fn from(m: &Model) -> Self {
        Self {
            schemas: m.schemas.clone(),
            enums: m.enums.iter().map(EnumDto::from).collect(),
            sequences: m.sequences.iter().map(SequenceDto::from).collect(),
            tables: m.tables.iter().map(TableDto::from).collect(),
            objects: m.objects.iter().map(ObjectDto::from).collect(),
        }
    }
}

impl From<&Enum> for EnumDto {
    fn from(e: &Enum) -> Self {
        Self {
            schema: e.name.schema.clone(),
            name: e.name.name.clone(),
            values: e.values.clone(),
        }
    }
}

impl From<&Sequence> for SequenceDto {
    fn from(s: &Sequence) -> Self {
        Self {
            schema: s.name.schema.clone(),
            name: s.name.name.clone(),
            start: s.start,
            increment: s.increment,
            min_value: s.min_value,
            max_value: s.max_value,
            cache: s.cache,
            cycle: s.cycle,
        }
    }
}

impl From<&SqlObject> for ObjectDto {
    fn from(o: &SqlObject) -> Self {
        Self {
            schema: o.name.schema.clone(),
            name: o.name.name.clone(),
            kind: o.kind.into(),
            create: o.create.clone(),
            drop: o.drop.clone(),
            depends_on: o.depends_on.iter().map(NameDto::from).collect(),
        }
    }
}

impl From<&Table> for TableDto {
    fn from(t: &Table) -> Self {
        Self {
            schema: t.name.schema.clone(),
            name: t.name.name.clone(),
            columns: t.columns.iter().map(ColumnDto::from).collect(),
            primary_key: t.primary_key.as_ref().map(|k| KeyDto {
                name: k.name.clone(),
                columns: k.columns.clone(),
            }),
            uniques: t
                .uniques
                .iter()
                .map(|u| UniqueDto {
                    name: u.name.clone(),
                    columns: u.columns.clone(),
                    nulls_not_distinct: u.nulls_not_distinct,
                })
                .collect(),
            indexes: t.indexes.iter().map(IndexDto::from).collect(),
            checks: t
                .checks
                .iter()
                .map(|c| CheckDto {
                    name: c.name.clone(),
                    expression: c.expression.clone(),
                })
                .collect(),
            foreign_keys: t
                .foreign_keys
                .iter()
                .map(|f| ForeignKeyDto {
                    name: f.name.clone(),
                    columns: f.columns.clone(),
                    references: NameDto::from(&f.references),
                    referenced_columns: f.referenced_columns.clone(),
                    on_delete: f.on_delete.into(),
                    on_update: f.on_update.into(),
                    deferral: f.deferral.map(Into::into),
                })
                .collect(),
            rls_enabled: t.rls_enabled,
        }
    }
}

impl From<&Column> for ColumnDto {
    fn from(c: &Column) -> Self {
        Self {
            name: c.name.clone(),
            ty: TypeDto::from(&c.ty),
            not_null: c.not_null,
            default: match &c.default {
                Some(DefaultValue::Sql(v)) => Some(DefaultDto::Sql(v.clone())),
                _ => None,
            },
            generated: c.generated.clone(),
            identity: c.identity.map(Into::into),
        }
    }
}

impl From<&SqlType> for TypeDto {
    fn from(t: &SqlType) -> Self {
        match t {
            SqlType::SmallInt => Self::SmallInt,
            SqlType::Integer => Self::Integer,
            SqlType::BigInt => Self::BigInt,
            SqlType::Numeric { precision, scale } => Self::Numeric {
                precision: *precision,
                scale: *scale,
            },
            SqlType::Real => Self::Real,
            SqlType::DoublePrecision => Self::DoublePrecision,
            SqlType::Boolean => Self::Boolean,
            SqlType::Text => Self::Text,
            SqlType::Varchar(Some(n)) => Self::Varchar(*n),
            SqlType::Varchar(None) => Self::VarcharUnbounded,
            SqlType::Char(Some(n)) => Self::Char(*n),
            SqlType::Char(None) => Self::CharDefault,
            SqlType::Uuid => Self::Uuid,
            SqlType::Date => Self::Date,
            SqlType::Time {
                precision,
                with_time_zone,
            } => Self::Time {
                precision: *precision,
                with_time_zone: *with_time_zone,
            },
            SqlType::Timestamp {
                precision,
                with_time_zone,
            } => Self::Timestamp {
                precision: *precision,
                with_time_zone: *with_time_zone,
            },
            SqlType::Interval { precision } => Self::Interval {
                precision: *precision,
            },
            SqlType::Bytea => Self::Bytea,
            SqlType::Json => Self::Json,
            SqlType::Jsonb => Self::Jsonb,
            SqlType::Inet => Self::Inet,
            SqlType::Cidr => Self::Cidr,
            SqlType::Enum(n) => Self::Enum(NameDto::from(n)),
            SqlType::Custom(s) => Self::Custom(s.clone()),
            SqlType::Array(inner) => Self::Array(Box::new(Self::from(&**inner))),
        }
    }
}

fn method_name(m: &IndexMethod) -> String {
    match m {
        IndexMethod::Btree => "btree".to_owned(),
        IndexMethod::Hash => "hash".to_owned(),
        IndexMethod::Gist => "gist".to_owned(),
        IndexMethod::SpGist => "spgist".to_owned(),
        IndexMethod::Gin => "gin".to_owned(),
        IndexMethod::Brin => "brin".to_owned(),
        IndexMethod::Other(name) => name.clone(),
    }
}

impl From<&Index> for IndexDto {
    fn from(i: &Index) -> Self {
        Self {
            name: i.name.clone(),
            columns: i
                .columns
                .iter()
                .map(|c| IndexColumnDto {
                    key: match &c.key {
                        IndexKey::Column(n) => IndexKeyDto::Column(n.clone()),
                        IndexKey::Expression(e) => IndexKeyDto::Expression(e.clone()),
                    },
                    order: c.order.into(),
                    nulls: c.nulls.map(Into::into),
                    opclass: c.opclass.clone(),
                })
                .collect(),
            unique: i.unique,
            method: method_name(&i.method),
            where_clause: i.where_clause.clone(),
            include: i.include.clone(),
        }
    }
}

// ---- wire -> model -----------------------------------------------------------------------------------------------

impl From<SchemaDto> for Model {
    fn from(s: SchemaDto) -> Self {
        Self {
            schemas: s.schemas,
            enums: s.enums.into_iter().map(Enum::from).collect(),
            sequences: s.sequences.into_iter().map(Sequence::from).collect(),
            tables: s.tables.into_iter().map(Table::from).collect(),
            objects: s.objects.into_iter().map(SqlObject::from).collect(),
        }
    }
}

impl From<EnumDto> for Enum {
    fn from(e: EnumDto) -> Self {
        Self {
            name: ObjectName::new(e.schema, e.name),
            values: e.values,
            renamed_from: None,
        }
    }
}

impl From<SequenceDto> for Sequence {
    fn from(s: SequenceDto) -> Self {
        Self {
            name: ObjectName::new(s.schema, s.name),
            start: s.start,
            increment: s.increment,
            min_value: s.min_value,
            max_value: s.max_value,
            cache: s.cache,
            cycle: s.cycle,
        }
    }
}

impl From<ObjectDto> for SqlObject {
    fn from(o: ObjectDto) -> Self {
        Self {
            name: ObjectName::new(o.schema, o.name),
            kind: o.kind.into(),
            create: o.create,
            drop: o.drop,
            depends_on: o.depends_on.into_iter().map(ObjectName::from).collect(),
        }
    }
}

impl From<TableDto> for Table {
    fn from(t: TableDto) -> Self {
        Self {
            name: ObjectName::new(t.schema, t.name),
            columns: t.columns.into_iter().map(Column::from).collect(),
            primary_key: t.primary_key.map(|k| PrimaryKey {
                name: k.name,
                columns: k.columns,
            }),
            uniques: t
                .uniques
                .into_iter()
                .map(|u| Unique {
                    name: u.name,
                    columns: u.columns,
                    nulls_not_distinct: u.nulls_not_distinct,
                })
                .collect(),
            indexes: t.indexes.into_iter().map(Index::from).collect(),
            checks: t
                .checks
                .into_iter()
                .map(|c| Check {
                    name: c.name,
                    expression: c.expression,
                })
                .collect(),
            foreign_keys: t
                .foreign_keys
                .into_iter()
                .map(|f| ForeignKey {
                    name: f.name,
                    columns: f.columns,
                    references: f.references.into(),
                    referenced_columns: f.referenced_columns,
                    on_delete: f.on_delete.into(),
                    on_update: f.on_update.into(),
                    deferral: f.deferral.map(Into::into),
                })
                .collect(),
            rls_enabled: t.rls_enabled,
            renamed_from: None,
        }
    }
}

impl From<ColumnDto> for Column {
    fn from(c: ColumnDto) -> Self {
        Self {
            name: c.name,
            ty: c.ty.into(),
            not_null: c.not_null,
            default: c.default.map(|DefaultDto::Sql(v)| DefaultValue::Sql(v)),
            generated: c.generated,
            identity: c.identity.map(Into::into),
            renamed_from: None,
        }
    }
}

impl From<TypeDto> for SqlType {
    fn from(t: TypeDto) -> Self {
        match t {
            TypeDto::SmallInt => Self::SmallInt,
            TypeDto::Integer => Self::Integer,
            TypeDto::BigInt => Self::BigInt,
            TypeDto::Numeric { precision, scale } => Self::Numeric { precision, scale },
            TypeDto::Real => Self::Real,
            TypeDto::DoublePrecision => Self::DoublePrecision,
            TypeDto::Boolean => Self::Boolean,
            TypeDto::Text => Self::Text,
            TypeDto::Varchar(n) => Self::Varchar(Some(n)),
            TypeDto::VarcharUnbounded => Self::Varchar(None),
            TypeDto::Char(n) => Self::Char(Some(n)),
            TypeDto::CharDefault => Self::Char(None),
            TypeDto::Uuid => Self::Uuid,
            TypeDto::Date => Self::Date,
            TypeDto::Time {
                precision,
                with_time_zone,
            } => Self::Time {
                precision,
                with_time_zone,
            },
            TypeDto::Timestamp {
                precision,
                with_time_zone,
            } => Self::Timestamp {
                precision,
                with_time_zone,
            },
            TypeDto::Interval { precision } => Self::Interval { precision },
            TypeDto::Bytea => Self::Bytea,
            TypeDto::Json => Self::Json,
            TypeDto::Jsonb => Self::Jsonb,
            TypeDto::Inet => Self::Inet,
            TypeDto::Cidr => Self::Cidr,
            TypeDto::Enum(n) => Self::Enum(n.into()),
            TypeDto::Custom(s) => Self::Custom(s),
            TypeDto::Array(inner) => Self::Array(Box::new((*inner).into())),
        }
    }
}

impl From<IndexDto> for Index {
    fn from(i: IndexDto) -> Self {
        Self {
            name: i.name,
            columns: i
                .columns
                .into_iter()
                .map(|c| IndexColumn {
                    key: match c.key {
                        IndexKeyDto::Column(n) => IndexKey::Column(n),
                        IndexKeyDto::Expression(e) => IndexKey::Expression(e),
                    },
                    order: c.order.into(),
                    nulls: c.nulls.map(Into::into),
                    opclass: c.opclass,
                })
                .collect(),
            unique: i.unique,
            // As written: `from_name` would fold "GIN" to `gin` and hide it from the canonical-form check.
            method: match IndexMethod::from_name(&i.method) {
                IndexMethod::Other(_) => IndexMethod::Other(i.method),
                known if method_name(&known) == i.method => known,
                _ => IndexMethod::Other(i.method),
            },
            where_clause: i.where_clause,
            include: i.include,
        }
    }
}
