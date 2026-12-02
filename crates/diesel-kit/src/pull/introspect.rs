//! `pg_catalog` -> [`Model`]. Structured queries (`pg_get_expr`, `pg_get_indexdef`, `format_type`...), run in one
//! read-only `REPEATABLE READ` transaction with `search_path = pg_catalog`, so the text PostgreSQL deparses does not
//! depend on the session (every non-system name is schema-qualified) and the read is one consistent snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use postgres::types::ToSql;
use postgres::{Client, IsolationLevel, Row, Transaction};
use sha2::{Digest, Sha256};

use super::{Options, PullError};
use crate::model::{
    Check, Column, DefaultValue, Deferral, Enum, ForeignKey, IdentityKind, Index, IndexColumn,
    IndexKey, IndexMethod, Model, NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence,
    SortOrder, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};

type Oid = u32;

/// Identity columns `(table, attnum)` -> their sequence's name and options.
type IdentitySequences = HashMap<(Oid, i16), (String, SeqParams)>;

/// A privilege: grantor, grantee (`None` is `PUBLIC`), privilege, with grant option.
type Privilege = (String, Option<String>, String, bool);

/// Type names the macro reserves: an enum named like one cannot be written in `schema!`.
pub(super) const BUILTIN_TYPES: &[&str] = &[
    "smallint",
    "int2",
    "integer",
    "int",
    "int4",
    "bigint",
    "int8",
    "numeric",
    "decimal",
    "real",
    "float4",
    "double",
    "double_precision",
    "float8",
    "boolean",
    "bool",
    "text",
    "varchar",
    "char",
    "uuid",
    "date",
    "time",
    "timetz",
    "timestamp",
    "timestamptz",
    "interval",
    "bytea",
    "json",
    "jsonb",
    "inet",
    "cidr",
    "custom",
];

const MAX_NAME_BYTES: usize = 63;

#[allow(clippy::needless_pass_by_value)] // used as `.map_err(db)`
fn db(e: postgres::Error) -> PullError {
    PullError::Db(
        e.as_db_error()
            .map_or_else(|| e.to_string(), |d| d.message().to_owned()),
    )
}

fn unsupported(object: impl Into<String>, reason: impl Into<String>) -> PullError {
    PullError::Unsupported {
        object: object.into(),
        reason: reason.into(),
    }
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn qualified(name: &ObjectName) -> String {
    format!("{}.{}", quote(&name.schema), quote(&name.name))
}

fn hex8(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .take(4)
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// A name for a raw object: at most 63 bytes (clipped on a character boundary, with a hash so clipped names stay
/// different), as the model requires of every name.
fn clip(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_owned();
    }
    let mut end = MAX_NAME_BYTES - 9;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_{}", &name[..end], hex8(name))
}

/// `NOT EXISTS` an extension that owns the object (`pg_depend` type `e`).
fn not_ext(class: &str, oid: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = '{class}'::regclass AND x.objid = {oid} AND x.deptype = 'e')"
    )
}

/// Reads a column without panicking: a NULL where the catalog never has one means the catalog changed under the read.
trait RowExt {
    fn col<'a, T: postgres::types::FromSql<'a>>(&'a self, name: &str) -> Result<T, PullError>;
}

impl RowExt for Row {
    fn col<'a, T: postgres::types::FromSql<'a>>(&'a self, name: &str) -> Result<T, PullError> {
        self.try_get(name).map_err(|_| PullError::ConcurrentDdl)
    }
}

type Params<'a> = [&'a (dyn ToSql + Sync)];

struct Cx<'a, 'c> {
    tx: &'a mut Transaction<'c>,
    schemas: Vec<String>,
}

impl Cx<'_, '_> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Row>, PullError> {
        let schemas = self.schemas.clone();
        let params: &Params<'_> = &[&schemas];
        self.tx.query(sql, params).map_err(db)
    }
}

/// Reads the schemas selected by `options` into a [`Model`]. Sorted and deterministic; never validates (see
/// [`Model::validate`]); fails with [`PullError::Unsupported`] on what the model cannot hold, even as raw SQL.
///
/// The `pg_get_*` functions read the live catalog, not the transaction's snapshot, so DDL running at the same time can
/// make a read fail halfway. Such a read is repeated (up to three times, each one a fresh snapshot); if it never finds a
/// quiet moment the result is [`PullError::ConcurrentDdl`], never a half-read model.
///
/// # Errors
/// See [`PullError`].
pub fn introspect(client: &mut Client, options: &Options) -> Result<Model, PullError> {
    const ATTEMPTS: usize = 3;
    for attempt in 1..=ATTEMPTS {
        match read_once(client, options) {
            Err(e) if is_concurrent(&e) => {
                if attempt == ATTEMPTS {
                    return Err(PullError::ConcurrentDdl);
                }
            }
            other => return other,
        }
    }
    Err(PullError::ConcurrentDdl)
}

/// Errors PostgreSQL gives when an object disappears between the snapshot and the `pg_get_*` call.
fn is_concurrent(e: &PullError) -> bool {
    match e {
        PullError::ConcurrentDdl => true,
        PullError::Db(m) => [
            "cache lookup failed",
            "with OID",
            "could not find tuple",
            "could not open relation",
        ]
        .iter()
        .any(|p| m.contains(p)),
        _ => false,
    }
}

fn read_once(client: &mut Client, options: &Options) -> Result<Model, PullError> {
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(db)?;
    tx.batch_execute("SET LOCAL search_path = pg_catalog")
        .map_err(db)?;
    let schemas = selected_schemas(&mut tx, options)?;
    let mut cx = Cx {
        tx: &mut tx,
        schemas,
    };
    Reader::default().read(&mut cx)
}

fn selected_schemas(tx: &mut Transaction<'_>, options: &Options) -> Result<Vec<String>, PullError> {
    let rows = tx
        .query(
            &format!(
                "SELECT n.nspname::text AS name FROM pg_namespace n
                  WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' AND n.nspname <> 'diesel_kit'
                    AND {} ORDER BY 1",
                not_ext("pg_namespace", "n.oid")
            ),
            &[],
        )
        .map_err(db)?;
    let all = rows
        .iter()
        .map(|r| r.col("name"))
        .collect::<Result<Vec<String>, _>>()?;
    let all: Vec<String> = all
        .into_iter()
        .filter(|s| !options.exclude.contains(s))
        .collect();
    if options.schemas.is_empty() {
        return Ok(all);
    }
    let mut chosen = BTreeSet::new();
    for s in &options.schemas {
        if !all.contains(s) {
            return Err(PullError::UnknownSchema(s.clone()));
        }
        chosen.insert(s.clone());
    }
    Ok(chosen.into_iter().collect())
}

/// The class of an object a raw object can depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Class {
    Rel,
    Proc,
    Type,
    Policy,
}

/// A raw object before its name is final.
struct Raw {
    name: ObjectName,
    kind: SqlObjectKind,
    create: String,
    drop: String,
    /// Already final names (tables, enums...).
    depends: Vec<ObjectName>,
    /// Resolved from the catalog once every name is known.
    catalog_deps: Vec<(Class, Oid)>,
    /// The catalog object this raw object stands for.
    key: Option<(Class, Oid)>,
    /// Created after every extension.
    after_extensions: bool,
}

impl Raw {
    fn new(name: ObjectName, kind: SqlObjectKind, create: String, drop: String) -> Self {
        Self {
            name,
            kind,
            create,
            drop,
            depends: Vec::new(),
            catalog_deps: Vec::new(),
            key: None,
            after_extensions: false,
        }
    }
}

#[derive(Default)]
struct Reader {
    enums: HashMap<Oid, ObjectName>,
    /// Tables, views and standalone sequences.
    rels: HashMap<Oid, ObjectName>,
    raws: Vec<Raw>,
}

struct SeqParams {
    start: i64,
    increment: i64,
    min: i64,
    max: i64,
    cache: i64,
    cycle: bool,
}

impl SeqParams {
    fn of(r: &Row) -> Result<Self, PullError> {
        Ok(Self {
            start: r.col("start")?,
            increment: r.col("increment")?,
            min: r.col("min")?,
            max: r.col("max")?,
            cache: r.col("cache")?,
            cycle: r.col("cycle")?,
        })
    }
}

impl Reader {
    fn read(mut self, cx: &mut Cx<'_, '_>) -> Result<Model, PullError> {
        reject_unsupported(cx)?;
        let mut model = Model::new();
        model.schemas = cx
            .schemas
            .iter()
            .filter(|s| *s != ObjectName::PUBLIC)
            .cloned()
            .collect();
        self.enums(cx, &mut model)?;
        let identity = self.sequences(cx, &mut model)?;
        self.extensions(cx)?;
        self.domains(cx)?;
        self.tables(cx, &mut model, &identity)?;
        self.views(cx)?;
        self.grants(cx)?;
        self.functions(cx)?;
        self.triggers(cx)?;
        self.policies(cx)?;
        self.finish(cx, model)
    }

    // ---- enums, sequences --------------------------------------------------------------------------------------

    fn enums(&mut self, cx: &mut Cx<'_, '_>, model: &mut Model) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT t.oid, n.nspname::text AS schema, t.typname::text AS name,
                    ARRAY(SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder) AS labels
               FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
              WHERE t.typtype = 'e' AND n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_type", "t.oid")
        ))?;
        for r in &rows {
            let name = ObjectName::new(r.col::<String>("schema")?, r.col::<String>("name")?);
            if BUILTIN_TYPES.contains(&name.name.as_str()) {
                return Err(unsupported(
                    format!("enum {name}"),
                    "its name is a built-in type name of the schema! macro; rename it",
                ));
            }
            self.enums.insert(r.col("oid")?, name.clone());
            model
                .enums
                .push(Enum::new(name, r.col::<Vec<String>>("labels")?));
        }
        Ok(())
    }

    /// Standalone and owned sequences go to the model; the parameters of identity sequences come back for the columns.
    fn sequences(
        &mut self,
        cx: &mut Cx<'_, '_>,
        model: &mut Model,
    ) -> Result<IdentitySequences, PullError> {
        let rows = cx.rows(&format!(
            "SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name,
                    s.seqstart AS start, s.seqincrement AS increment, s.seqmin AS min, s.seqmax AS max,
                    s.seqcache AS cache, s.seqcycle AS cycle, d.deptype::text AS deptype,
                    d.refobjid AS owner, d.refobjsubid::int2 AS owner_column
               FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               LEFT JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid
                                    AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('i', 'a')
              WHERE n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_class", "c.oid")
        ))?;
        let mut identity = HashMap::new();
        for r in &rows {
            let name = ObjectName::new(r.col::<String>("schema")?, r.col::<String>("name")?);
            let p = SeqParams::of(r)?;
            if r.col::<Option<String>>("deptype")?.as_deref() == Some("i") {
                identity.insert(
                    (r.col("owner")?, r.col("owner_column")?),
                    (name.to_string(), p),
                );
                continue;
            }
            self.rels.insert(r.col("oid")?, name.clone());
            model.sequences.push(sequence(name, &p));
        }
        Ok(identity)
    }

    // ---- tables ------------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_lines)] // one pass over the relations, constraints and indexes keeps the grouping local
    fn tables(
        &mut self,
        cx: &mut Cx<'_, '_>,
        model: &mut Model,
        identity: &IdentitySequences,
    ) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name, c.relrowsecurity AS rls,
                    c.relforcerowsecurity AS force_rls, c.reloptions::text[] AS options, c.relreplident::text AS replident
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE c.relkind = 'r' AND n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_class", "c.oid")
        ))?;
        let mut tables: Vec<(Oid, Table)> = Vec::new();
        for r in &rows {
            let name = ObjectName::new(r.col::<String>("schema")?, r.col::<String>("name")?);
            let oid: Oid = r.col("oid")?;
            self.rels.insert(oid, name.clone());
            let mut table = Table::new(name.clone());
            table.rls_enabled = r.col("rls")?;
            if r.col::<bool>("force_rls")? {
                self.table_raw(
                    &name,
                    "force_rls",
                    format!("ALTER TABLE {} FORCE ROW LEVEL SECURITY", qualified(&name)),
                    format!(
                        "ALTER TABLE {} NO FORCE ROW LEVEL SECURITY",
                        qualified(&name)
                    ),
                );
            }
            if let Some(options) = r.col::<Option<Vec<String>>>("options")? {
                let keys: Vec<&str> = options
                    .iter()
                    .map(|o| o.split_once('=').map_or(o.as_str(), |(k, _)| k))
                    .collect();
                self.table_raw(
                    &name,
                    "options",
                    format!(
                        "ALTER TABLE {} SET ({})",
                        qualified(&name),
                        options.join(", ")
                    ),
                    format!(
                        "ALTER TABLE {} RESET ({})",
                        qualified(&name),
                        keys.join(", ")
                    ),
                );
            }
            let identity_sql = match r.col::<String>("replident")?.as_str() {
                "n" => Some("NOTHING"),
                "f" => Some("FULL"),
                "d" => None,
                _ => {
                    return Err(unsupported(
                        format!("table {name}"),
                        "REPLICA IDENTITY USING INDEX is not supported",
                    ));
                }
            };
            if let Some(kind) = identity_sql {
                self.table_raw(
                    &name,
                    "replica_identity",
                    format!("ALTER TABLE {} REPLICA IDENTITY {kind}", qualified(&name)),
                    format!("ALTER TABLE {} REPLICA IDENTITY DEFAULT", qualified(&name)),
                );
            }
            tables.push((oid, table));
        }
        self.columns(cx, &mut tables, identity)?;
        self.constraints(cx, &mut tables)?;
        self.indexes(cx, &mut tables)?;
        for (_, mut t) in tables {
            t.uniques.sort_by(|a, b| a.name.cmp(&b.name));
            t.indexes.sort_by(|a, b| a.name.cmp(&b.name));
            t.checks.sort_by(|a, b| a.name.cmp(&b.name));
            t.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));
            model.tables.push(t);
        }
        Ok(())
    }

    /// A raw object that depends on one table: `<table>.<what>` in the table's schema.
    fn table_raw(&mut self, table: &ObjectName, what: &str, create: String, drop: String) {
        let mut raw = Raw::new(
            ObjectName::new(table.schema.clone(), format!("{}.{what}", table.name)),
            SqlObjectKind::Other,
            create,
            drop,
        );
        raw.depends.push(table.clone());
        self.raws.push(raw);
    }

    #[allow(clippy::too_many_lines)] // the row -> column mapping is one flat sequence of checks
    fn columns(
        &self,
        cx: &mut Cx<'_, '_>,
        tables: &mut [(Oid, Table)],
        identity: &IdentitySequences,
    ) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT a.attrelid AS rel, a.attnum AS num, a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS format,
                    a.atttypid AS typid, t.typtype::text AS typtype, t.typcategory::text AS category, t.typelem AS elem,
                    et.typtype::text AS elem_typtype, a.attnotnull AS not_null, a.attidentity::text AS identity,
                    a.attgenerated::text AS generated, pg_get_expr(ad.adbin, ad.adrelid) AS expr,
                    a.attcollation AS collation, t.typcollation AS type_collation
               FROM pg_attribute a
               JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               JOIN pg_type t ON t.oid = a.atttypid
               LEFT JOIN pg_type et ON et.oid = t.typelem AND t.typcategory = 'A'
               LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
              WHERE c.relkind = 'r' AND a.attnum > 0 AND NOT a.attisdropped AND n.nspname::text = ANY($1) AND {}
              ORDER BY a.attrelid, a.attnum",
            not_ext("pg_class", "c.oid")
        ))?;
        for r in &rows {
            let rel: Oid = r.col("rel")?;
            let Some((_, table)) = tables.iter_mut().find(|(oid, _)| *oid == rel) else {
                continue;
            };
            let name: String = r.col("name")?;
            let place = format!("column {}.{name}", table.name);
            let format: String = r.col("format")?;
            let collation: Oid = r.col("collation")?;
            if collation != 0 && collation != r.col::<Oid>("type_collation")? {
                return Err(unsupported(place, "it has its own collation"));
            }
            let ty = self.column_type(r, &format, &place)?;
            let mut column = Column::new(name, ty);
            column.not_null = r.col("not_null")?;
            let expr: Option<String> = r.col("expr")?;
            match r.col::<String>("generated")?.as_str() {
                "" => column.default = expr.map(DefaultValue::Sql),
                "s" => column.generated = expr,
                _ => {
                    return Err(unsupported(
                        place,
                        "virtual generated columns are not supported",
                    ));
                }
            }
            column.identity = match r.col::<String>("identity")?.as_str() {
                "a" => Some(IdentityKind::Always),
                "d" => Some(IdentityKind::ByDefault),
                _ => None,
            };
            if column.identity.is_some() {
                let key = (rel, r.col::<i16>("num")?);
                let Some((seq, p)) = identity.get(&key) else {
                    return Err(unsupported(place, "its identity sequence was not found"));
                };
                let max = match format.as_str() {
                    "smallint" => i64::from(i16::MAX),
                    "integer" => i64::from(i32::MAX),
                    _ => i64::MAX,
                };
                if (p.start, p.increment, p.min, p.max, p.cache, p.cycle)
                    != (1, 1, 1, max, 1, false)
                {
                    return Err(unsupported(
                        place,
                        format!(
                            "its identity sequence {seq} has non-default options, which the model cannot hold"
                        ),
                    ));
                }
            }
            table.columns.push(column);
        }
        Ok(())
    }

    fn column_type(&self, r: &Row, format: &str, place: &str) -> Result<SqlType, PullError> {
        let enum_of = |oid: Oid| {
            self.enums.get(&oid).cloned().ok_or_else(|| {
                unsupported(
                    place.to_owned(),
                    format!("its enum type {format} is in a schema that is not pulled"),
                )
            })
        };
        let row_type = || {
            unsupported(
                place.to_owned(),
                "its type is a table's row type (or a composite type), which the model cannot create",
            )
        };
        if r.col::<String>("typtype")? == "c" {
            return Err(row_type());
        }
        if r.col::<String>("typtype")? == "e" {
            return enum_of(r.col("typid")?).map(SqlType::Enum);
        }
        if r.col::<String>("category")? == "A" {
            if r.col::<Option<String>>("elem_typtype")?.as_deref() == Some("c") {
                return Err(row_type());
            }
            let element = if r.col::<Option<String>>("elem_typtype")?.as_deref() == Some("e") {
                SqlType::Enum(enum_of(r.col("elem")?)?)
            } else {
                parse_type(format.trim_end_matches("[]"))
            };
            return Ok(element.array());
        }
        Ok(parse_type(format))
    }

    #[allow(clippy::too_many_lines)] // one match per constraint kind
    fn constraints(
        &mut self,
        cx: &mut Cx<'_, '_>,
        tables: &mut [(Oid, Table)],
    ) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT co.conrelid AS rel, co.conname::text AS name, co.contype::text AS kind,
                    ARRAY(SELECT a.attname::text FROM unnest(co.conkey) WITH ORDINALITY k(num, ord)
                           JOIN pg_attribute a ON a.attrelid = co.conrelid AND a.attnum = k.num ORDER BY k.ord) AS cols,
                    ARRAY(SELECT a.attname::text FROM unnest(co.confkey) WITH ORDINALITY k(num, ord)
                           JOIN pg_attribute a ON a.attrelid = co.confrelid AND a.attnum = k.num ORDER BY k.ord) AS refcols,
                    co.confrelid AS refrel, pg_get_expr(co.conbin, co.conrelid) AS expr, pg_get_constraintdef(co.oid) AS def,
                    co.condeferrable AS deferrable, co.condeferred AS deferred, co.convalidated AS validated,
                    co.connoinherit AS noinherit, co.confupdtype::text AS upd, co.confdeltype::text AS del,
                    co.confmatchtype::text AS matchtype, co.confdelsetcols IS NOT NULL AS delsetcols,
                    ic.reloptions::text[] AS index_options, ic.relname::text AS index_name,
                    coalesce(i.indnullsnotdistinct, false) AS nnd, coalesce(i.indnatts > i.indnkeyatts, false) AS has_include
               FROM pg_constraint co JOIN pg_class c ON c.oid = co.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               LEFT JOIN pg_index i ON i.indexrelid = co.conindid AND co.contype IN ('p', 'u')
               LEFT JOIN pg_class ic ON ic.oid = i.indexrelid
              WHERE co.contype IN ('p', 'u', 'c', 'f', 'x') AND c.relkind = 'r' AND co.conparentid = 0
                AND n.nspname::text = ANY($1) AND {}
              ORDER BY co.conrelid, co.conname",
            not_ext("pg_class", "c.oid")
        ))?;
        for r in &rows {
            let rel: Oid = r.col("rel")?;
            let Some((_, table)) = tables.iter_mut().find(|(oid, _)| *oid == rel) else {
                continue;
            };
            let name: String = r.col("name")?;
            let cols: Vec<String> = r.col("cols")?;
            let kind: String = r.col("kind")?;
            let place = format!("constraint {} of table {}", name, table.name);
            let plain_key = !r.col::<bool>("deferrable")? && !r.col::<bool>("has_include")?;
            if plain_key
                && matches!(kind.as_str(), "p" | "u")
                && let Some(options) = r.col::<Option<Vec<String>>>("index_options")?
            {
                {
                    let index =
                        ObjectName::new(table.name.schema.clone(), r.col::<String>("index_name")?);
                    let keys: Vec<&str> = options
                        .iter()
                        .map(|o| o.split_once('=').map_or(o.as_str(), |(k, _)| k))
                        .collect();
                    let mut raw = Raw::new(
                        ObjectName::new(
                            table.name.schema.clone(),
                            format!("{}.{}.options", table.name.name, name),
                        ),
                        SqlObjectKind::Other,
                        format!(
                            "ALTER INDEX {} SET ({})",
                            qualified(&index),
                            options.join(", ")
                        ),
                        format!(
                            "ALTER INDEX {} RESET ({})",
                            qualified(&index),
                            keys.join(", ")
                        ),
                    );
                    raw.depends.push(table.name.clone());
                    self.raws.push(raw);
                }
            }
            match kind.as_str() {
                "p" if plain_key => {
                    table.primary_key = Some(PrimaryKey {
                        name,
                        columns: cols,
                    });
                }
                "p" => {
                    return Err(unsupported(
                        place,
                        "a deferrable primary key or one with INCLUDE columns is not supported",
                    ));
                }
                "u" if plain_key => table.uniques.push(Unique {
                    name,
                    columns: cols,
                    nulls_not_distinct: r.col("nnd")?,
                }),
                "c" if r.col::<bool>("validated")? && !r.col::<bool>("noinherit")? => {
                    table
                        .checks
                        .push(Check::new(name, r.col::<String>("expr")?));
                }
                "f" if r.col::<bool>("validated")?
                    && r.col::<String>("matchtype")? == "s"
                    && !r.col::<bool>("delsetcols")? =>
                {
                    let refrel: Oid = r.col("refrel")?;
                    let Some(target) = self.rels.get(&refrel).cloned() else {
                        return Err(unsupported(
                            place,
                            "it references a table that is not pulled (another schema or an extension)",
                        ));
                    };
                    let deferral = match (r.col::<bool>("deferrable")?, r.col::<bool>("deferred")?)
                    {
                        (false, _) => None,
                        (true, false) => Some(Deferral::InitiallyImmediate),
                        (true, true) => Some(Deferral::InitiallyDeferred),
                    };
                    table.foreign_keys.push(ForeignKey {
                        name,
                        columns: cols,
                        references: target,
                        referenced_columns: r.col("refcols")?,
                        on_delete: action(&r.col::<String>("del")?),
                        on_update: action(&r.col::<String>("upd")?),
                        deferral,
                    });
                }
                // Anything else (exclusion, NOT VALID, NO INHERIT, MATCH FULL, deferrable unique...): the database's
                // own definition, as a raw object.
                _ => {
                    let table_name = table.name.clone();
                    let mut raw = Raw::new(
                        ObjectName::new(
                            table_name.schema.clone(),
                            format!("{}.{name}", table_name.name),
                        ),
                        SqlObjectKind::Other,
                        format!(
                            "ALTER TABLE {} ADD CONSTRAINT {} {}",
                            qualified(&table_name),
                            quote(&name),
                            r.col::<String>("def")?
                        ),
                        format!(
                            "ALTER TABLE {} DROP CONSTRAINT {}",
                            qualified(&table_name),
                            quote(&name)
                        ),
                    );
                    raw.depends.push(table_name);
                    if let Some(target) = self.rels.get(&r.col::<Oid>("refrel")?) {
                        raw.depends.push(target.clone());
                    }
                    self.raws.push(raw);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // the header query and the per-column query are read together
    fn indexes(
        &mut self,
        cx: &mut Cx<'_, '_>,
        tables: &mut [(Oid, Table)],
    ) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT i.indexrelid AS oid, i.indrelid AS rel, ic.relname::text AS name, am.amname::text AS method,
                    i.indisunique AS is_unique, i.indisvalid AS valid, i.indnkeyatts::int4 AS keys,
                    i.indnullsnotdistinct AS nnd, pg_get_expr(i.indpred, i.indrelid) AS predicate,
                    (ic.reloptions IS NOT NULL OR ic.reltablespace <> 0) AS storage, pg_get_indexdef(i.indexrelid) AS def,
                    EXISTS (SELECT 1 FROM pg_constraint co WHERE co.conindid = i.indexrelid AND co.contype IN ('p', 'u', 'x')) AS backs,
                    i.indisreplident AS replident
               FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_class c ON c.oid = i.indrelid
               JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_am am ON am.oid = ic.relam
              WHERE c.relkind = 'r' AND n.nspname::text = ANY($1) AND {}
              ORDER BY i.indrelid, ic.relname",
            not_ext("pg_class", "c.oid")
        ))?;
        let key_rows = cx.rows(&format!(
            "SELECT i.indexrelid AS oid, k.n::int4 AS pos, a.attname::text AS column, pg_get_indexdef(i.indexrelid, k.n, false) AS expr,
                    CASE WHEN k.n <= i.indnkeyatts THEN i.indoption[k.n - 1]::int4 ELSE 0 END AS option,
                    CASE WHEN k.n <= i.indnkeyatts THEN i.indcollation[k.n - 1] ELSE 0::oid END AS collation,
                    CASE WHEN k.n > i.indnkeyatts OR oc.opcdefault THEN NULL
                         WHEN ons.nspname = 'pg_catalog' THEN quote_ident(oc.opcname)
                         ELSE quote_ident(ons.nspname) || '.' || quote_ident(oc.opcname) END AS opclass
               FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace
               CROSS JOIN LATERAL generate_series(1, i.indnatts::int) AS k(n)
               LEFT JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[k.n - 1]
               LEFT JOIN pg_opclass oc ON oc.oid = CASE WHEN k.n <= i.indnkeyatts THEN i.indclass[k.n - 1] END
               LEFT JOIN pg_namespace ons ON ons.oid = oc.opcnamespace
              WHERE c.relkind = 'r' AND n.nspname::text = ANY($1) AND {}
              ORDER BY i.indexrelid, k.n",
            not_ext("pg_class", "c.oid")
        ))?;
        let mut by_index: BTreeMap<Oid, Vec<&Row>> = BTreeMap::new();
        for r in &key_rows {
            by_index.entry(r.col("oid")?).or_default().push(r);
        }
        for r in &rows {
            if r.col::<bool>("backs")? {
                continue;
            }
            let rel: Oid = r.col("rel")?;
            let Some((_, table)) = tables.iter_mut().find(|(oid, _)| *oid == rel) else {
                continue;
            };
            let name: String = r.col("name")?;
            if r.col::<bool>("replident")? {
                return Err(unsupported(
                    format!("index {name} of table {}", table.name),
                    "REPLICA IDENTITY USING INDEX is not supported",
                ));
            }
            let keys = usize::try_from(r.col::<i32>("keys")?).unwrap_or(0);
            let mut index = Index::new(name.clone(), []);
            let mut exact = r.col::<bool>("valid")?
                && !r.col::<bool>("storage")?
                && !(r.col::<bool>("nnd")? && r.col::<bool>("is_unique")?);
            index.unique = r.col("is_unique")?;
            index.method = IndexMethod::from_name(&r.col::<String>("method")?);
            index.where_clause = r.col("predicate")?;
            for (n, k) in by_index
                .get(&r.col("oid")?)
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .enumerate()
            {
                let attname: Option<String> = k.col("column")?;
                if n >= keys {
                    index.include.extend(attname);
                    continue;
                }
                let key = match attname {
                    Some(n) => IndexKey::Column(n),
                    None => IndexKey::Expression(k.col("expr")?),
                };
                let option: i32 = k.col("option")?;
                let desc = option & 1 != 0;
                let nulls_first = option & 2 != 0;
                let column = IndexColumn {
                    key,
                    order: if desc {
                        SortOrder::Desc
                    } else {
                        SortOrder::Asc
                    },
                    // NULLS LAST is the default for ASC, NULLS FIRST for DESC.
                    nulls: (nulls_first != desc).then_some(if nulls_first {
                        NullsOrder::First
                    } else {
                        NullsOrder::Last
                    }),
                    opclass: k.col("opclass")?,
                };
                // The model has no per-column collation.
                let collation: Oid = k.col("collation")?;
                if collation != 0 && collation != 100 {
                    exact = false;
                }
                index.columns.push(column);
            }
            if exact {
                table.indexes.push(index);
            } else {
                let table_name = table.name.clone();
                let mut raw = Raw::new(
                    ObjectName::new(
                        table_name.schema.clone(),
                        format!("{}.{name}", table_name.name),
                    ),
                    SqlObjectKind::Other,
                    r.col::<String>("def")?,
                    format!(
                        "DROP INDEX {}",
                        qualified(&ObjectName::new(table_name.schema.clone(), name))
                    ),
                );
                raw.depends.push(table_name);
                self.raws.push(raw);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // the two ACL sides and their statements are read together
    /// Privileges on tables that differ from the owner's default, as one raw `Grant` per table.
    fn grants(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT c.oid AS rel, 'actual' AS side, pg_get_userbyid(x.grantor)::text AS grantor,
                    CASE WHEN x.grantee = 0 THEN NULL ELSE pg_get_userbyid(x.grantee)::text END AS grantee,
                    x.privilege_type::text AS privilege, x.is_grantable AS grantable, pg_get_userbyid(c.relowner)::text AS owner
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
               CROSS JOIN LATERAL aclexplode(c.relacl) x
              WHERE c.relkind IN ('r', 'v') AND c.relacl IS NOT NULL AND n.nspname::text = ANY($1) AND {0}
             UNION ALL
             SELECT c.oid, 'default', pg_get_userbyid(x.grantor)::text,
                    CASE WHEN x.grantee = 0 THEN NULL ELSE pg_get_userbyid(x.grantee)::text END,
                    x.privilege_type::text, x.is_grantable, pg_get_userbyid(c.relowner)::text
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
               CROSS JOIN LATERAL aclexplode(acldefault('r', c.relowner)) x
              WHERE c.relkind IN ('r', 'v') AND c.relacl IS NOT NULL AND n.nspname::text = ANY($1) AND {0}",
            not_ext("pg_class", "c.oid")
        ))?;
        let mut actual: BTreeMap<Oid, BTreeSet<Privilege>> = BTreeMap::new();
        let mut default: BTreeMap<Oid, BTreeSet<Privilege>> = BTreeMap::new();
        for r in &rows {
            let entry = (
                r.col::<String>("grantor")?,
                r.col::<Option<String>>("grantee")?,
                r.col::<String>("privilege")?,
                r.col::<bool>("grantable")?,
            );
            let side = if r.col::<String>("side")? == "actual" {
                &mut actual
            } else {
                &mut default
            };
            side.entry(r.col("rel")?).or_default().insert(entry);
        }
        let mut relations: Vec<(Oid, ObjectName)> = self
            .rels
            .iter()
            .filter(|(oid, _)| actual.contains_key(oid))
            .map(|(oid, n)| (*oid, n.clone()))
            .collect();
        relations.sort_by(|a, b| a.1.cmp(&b.1));
        for (oid, name) in &relations {
            let Some(have) = actual.get(oid) else {
                continue;
            };
            let want = default.get(oid).cloned().unwrap_or_default();
            let owner = want.iter().next().map_or_else(String::new, |e| e.0.clone());
            // grantee -> (privileges, with grant option)
            let group = |set: Vec<&Privilege>| {
                let mut out: BTreeMap<(Option<String>, bool), Vec<String>> = BTreeMap::new();
                for (_, grantee, privilege, grantable) in set {
                    out.entry((grantee.clone(), *grantable))
                        .or_default()
                        .push(privilege.clone());
                }
                out
            };
            if let Some(other) = have.iter().find(|e| e.0 != owner && !want.contains(*e)) {
                return Err(unsupported(
                    format!("table {name}"),
                    format!(
                        "privileges granted by {}, not by its owner, are not supported",
                        other.0
                    ),
                ));
            }
            let (mut create, mut drop) = (Vec::new(), Vec::new());
            let on = format!("ON TABLE {}", qualified(name));
            let role =
                |g: &Option<String>| g.as_ref().map_or_else(|| "PUBLIC".to_owned(), |g| quote(g));
            for ((grantee, grantable), privileges) in group(want.difference(have).collect()) {
                let option = if grantable { " WITH GRANT OPTION" } else { "" };
                create.push(format!(
                    "REVOKE {} {on} FROM {}",
                    privileges.join(", "),
                    role(&grantee)
                ));
                drop.push(format!(
                    "GRANT {} {on} TO {}{option}",
                    privileges.join(", "),
                    role(&grantee)
                ));
            }
            for ((grantee, grantable), privileges) in group(have.difference(&want).collect()) {
                let option = if grantable { " WITH GRANT OPTION" } else { "" };
                create.push(format!(
                    "GRANT {} {on} TO {}{option}",
                    privileges.join(", "),
                    role(&grantee)
                ));
                drop.push(format!(
                    "REVOKE {} {on} FROM {}",
                    privileges.join(", "),
                    role(&grantee)
                ));
            }
            if create.is_empty() {
                continue;
            }
            let mut raw = Raw::new(
                ObjectName::new(name.schema.clone(), format!("{}.grants", name.name)),
                SqlObjectKind::Grant,
                create.join(";\n"),
                drop.join(";\n"),
            );
            raw.depends.push(name.clone());
            self.raws.push(raw);
        }
        Ok(())
    }

    // ---- raw objects -------------------------------------------------------------------------------------------

    fn extensions(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx
            .tx
            .query(
                "SELECT e.extname::text AS name, n.nspname::text AS schema FROM pg_extension e
                   JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname <> 'plpgsql' ORDER BY 1",
                &[],
            )
            .map_err(db)?;
        for r in &rows {
            let (name, schema): (String, String) = (r.col("name")?, r.col("schema")?);
            if schema != "pg_catalog"
                && schema != ObjectName::PUBLIC
                && !cx.schemas.contains(&schema)
            {
                return Err(unsupported(
                    format!("extension {name}"),
                    format!("it is installed in schema {schema}, which is not pulled"),
                ));
            }
            let with = if schema == "pg_catalog" {
                String::new()
            } else {
                format!(" WITH SCHEMA {}", quote(&schema))
            };
            self.raws.push(Raw::new(
                ObjectName::public(&name),
                SqlObjectKind::Extension,
                format!("CREATE EXTENSION IF NOT EXISTS {}{with}", quote(&name)),
                format!("DROP EXTENSION {}", quote(&name)),
            ));
        }
        Ok(())
    }

    fn domains(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT t.oid, n.nspname::text AS schema, t.typname::text AS name, format_type(t.typbasetype, t.typtypmod) AS base,
                    t.typbasetype AS base_oid, t.typnotnull AS not_null, pg_get_expr(t.typdefaultbin, 0) AS default,
                    (SELECT quote_ident(cn.nspname) || '.' || quote_ident(co.collname) FROM pg_collation co
                       JOIN pg_namespace cn ON cn.oid = co.collnamespace
                      WHERE co.oid = t.typcollation AND t.typcollation <> bt.typcollation) AS collation,
                    ARRAY(SELECT 'CONSTRAINT ' || quote_ident(co.conname) || ' ' || pg_get_constraintdef(co.oid)
                            FROM pg_constraint co WHERE co.contypid = t.oid AND co.contype = 'c' ORDER BY co.conname) AS checks
               FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_type bt ON bt.oid = t.typbasetype
              WHERE t.typtype = 'd' AND n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_type", "t.oid")
        ))?;
        for r in &rows {
            let name = ObjectName::new(r.col::<String>("schema")?, r.col::<String>("name")?);
            let mut create = format!(
                "CREATE DOMAIN {} AS {}",
                qualified(&name),
                r.col::<String>("base")?
            );
            if let Some(c) = r.col::<Option<String>>("collation")? {
                let _ = write!(create, " COLLATE {c}");
            }
            if let Some(d) = r.col::<Option<String>>("default")? {
                let _ = write!(create, " DEFAULT {d}");
            }
            if r.col("not_null")? {
                create.push_str(" NOT NULL");
            }
            for c in r.col::<Vec<String>>("checks")? {
                let _ = write!(create, " {c}");
            }
            let mut raw = Raw::new(
                name.clone(),
                SqlObjectKind::Other,
                create,
                format!("DROP DOMAIN {}", qualified(&name)),
            );
            raw.key = Some((Class::Type, r.col("oid")?));
            raw.catalog_deps.push((Class::Type, r.col("base_oid")?));
            raw.after_extensions = true;
            self.raws.push(raw);
        }
        Ok(())
    }

    fn views(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT c.oid, n.nspname::text AS schema, c.relname::text AS name, c.reloptions::text[] AS options,
                    pg_get_viewdef(c.oid, true) AS def
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE c.relkind = 'v' AND n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_class", "c.oid")
        ))?;
        for r in &rows {
            let name = ObjectName::new(r.col::<String>("schema")?, r.col::<String>("name")?);
            let options = r
                .get::<_, Option<Vec<String>>>("options")
                .map_or_else(String::new, |o| format!(" WITH ({})", o.join(", ")));
            let def: String = r.col("def")?;
            let mut raw = Raw::new(
                name.clone(),
                SqlObjectKind::View,
                format!(
                    "CREATE VIEW {}{options} AS\n{}",
                    qualified(&name),
                    def.trim().trim_end_matches(';')
                ),
                format!("DROP VIEW {}", qualified(&name)),
            );
            raw.key = Some((Class::Rel, r.col("oid")?));
            raw.after_extensions = true;
            self.rels.insert(r.col("oid")?, name);
            self.raws.push(raw);
        }
        Ok(())
    }

    fn functions(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT p.oid, n.nspname::text AS schema, p.proname::text AS name, p.prokind::text AS kind,
                    CASE WHEN p.prokind IN ('f', 'p') THEN pg_get_functiondef(p.oid) END AS def,
                    pg_get_function_identity_arguments(p.oid) AS args,
                    (SELECT count(*) FROM pg_proc o WHERE o.pronamespace = p.pronamespace AND o.proname = p.proname) AS same
               FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
              WHERE n.nspname::text = ANY($1) AND p.prokind IN ('f', 'p', 'a', 'w') AND {}
              ORDER BY 2, 3, 6",
            not_ext("pg_proc", "p.oid")
        ))?;
        for r in &rows {
            let (schema, base, args): (String, String, String) =
                (r.col("schema")?, r.col("name")?, r.col("args")?);
            let kind: String = r.col("kind")?;
            if !matches!(kind.as_str(), "f" | "p") {
                return Err(unsupported(
                    format!("function {schema}.{base}({args})"),
                    "aggregate and window functions are not supported",
                ));
            }
            let sql_kind = if kind == "p" { "PROCEDURE" } else { "FUNCTION" };
            let overloaded = r.col::<i64>("same")? > 1;
            let name = ObjectName::new(
                schema.clone(),
                if overloaded {
                    format!("{base}({args})")
                } else {
                    base.clone()
                },
            );
            let mut raw = Raw::new(
                name,
                SqlObjectKind::Function,
                r.col::<String>("def")?,
                format!(
                    "DROP {sql_kind} {}({args})",
                    qualified(&ObjectName::new(schema, base))
                ),
            );
            raw.key = Some((Class::Proc, r.col("oid")?));
            raw.after_extensions = true;
            self.raws.push(raw);
        }
        Ok(())
    }

    fn triggers(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT t.tgrelid AS rel, t.tgname::text AS name, pg_get_triggerdef(t.oid) AS def, t.tgenabled::text AS enabled,
                    t.tgfoid AS func
               FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE NOT t.tgisinternal AND t.tgparentid = 0 AND c.relkind IN ('r', 'v')
                AND n.nspname::text = ANY($1) AND {}
              ORDER BY 1, 2",
            not_ext("pg_class", "c.oid")
        ))?;
        for r in &rows {
            let Some(table) = self.rels.get(&r.col::<Oid>("rel")?).cloned() else {
                continue;
            };
            let name: String = r.col("name")?;
            let mut create: String = r.col("def")?;
            let state = match r.col::<String>("enabled")?.as_str() {
                "D" => Some("DISABLE"),
                "R" => Some("ENABLE REPLICA"),
                "A" => Some("ENABLE ALWAYS"),
                _ => None,
            };
            if let Some(state) = state {
                let _ = write!(
                    create,
                    ";\nALTER TABLE {} {state} TRIGGER {}",
                    qualified(&table),
                    quote(&name)
                );
            }
            let mut raw = Raw::new(
                ObjectName::new(table.schema.clone(), format!("{}.{name}", table.name)),
                SqlObjectKind::Trigger,
                create,
                format!("DROP TRIGGER {} ON {}", quote(&name), qualified(&table)),
            );
            raw.depends.push(table);
            raw.catalog_deps.push((Class::Proc, r.col("func")?));
            self.raws.push(raw);
        }
        Ok(())
    }

    fn policies(&mut self, cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
        let rows = cx.rows(&format!(
            "SELECT p.oid, p.polrelid AS rel, p.polname::text AS name, p.polcmd::text AS cmd, p.polpermissive AS permissive,
                    ARRAY(SELECT CASE WHEN r = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(r)) END
                            FROM unnest(p.polroles) r ORDER BY 1) AS roles,
                    pg_get_expr(p.polqual, p.polrelid) AS using, pg_get_expr(p.polwithcheck, p.polrelid) AS check
               FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname::text = ANY($1) AND {}
              ORDER BY 2, 3",
            not_ext("pg_class", "c.oid")
        ))?;
        for r in &rows {
            let Some(table) = self.rels.get(&r.col::<Oid>("rel")?).cloned() else {
                continue;
            };
            let name: String = r.col("name")?;
            let mut create = format!("CREATE POLICY {} ON {}", quote(&name), qualified(&table));
            if !r.col::<bool>("permissive")? {
                create.push_str(" AS RESTRICTIVE");
            }
            match r.col::<String>("cmd")?.as_str() {
                "r" => create.push_str(" FOR SELECT"),
                "a" => create.push_str(" FOR INSERT"),
                "w" => create.push_str(" FOR UPDATE"),
                "d" => create.push_str(" FOR DELETE"),
                _ => {}
            }
            let roles: Vec<String> = r.col("roles")?;
            if roles != ["PUBLIC"] {
                let _ = write!(create, " TO {}", roles.join(", "));
            }
            if let Some(u) = r.col::<Option<String>>("using")? {
                let _ = write!(create, " USING ({u})");
            }
            if let Some(c) = r.col::<Option<String>>("check")? {
                let _ = write!(create, " WITH CHECK ({c})");
            }
            let mut raw = Raw::new(
                ObjectName::new(table.schema.clone(), format!("{}.{name}", table.name)),
                SqlObjectKind::Policy,
                create,
                format!("DROP POLICY {} ON {}", quote(&name), qualified(&table)),
            );
            raw.depends.push(table);
            raw.key = Some((Class::Policy, r.col("oid")?));
            self.raws.push(raw);
        }
        Ok(())
    }

    // ---- names and dependencies --------------------------------------------------------------------------------

    #[allow(clippy::too_many_lines)] // names, dependency map and assembly are one pass
    fn finish(self, cx: &mut Cx<'_, '_>, mut model: Model) -> Result<Model, PullError> {
        let Self {
            enums,
            rels,
            mut raws,
        } = self;
        // Final names: at most 63 bytes, and no two objects (or an object and a table, enum or sequence) share one.
        let mut taken: HashSet<ObjectName> = model
            .tables
            .iter()
            .map(|t| t.name.clone())
            .chain(model.enums.iter().map(|e| e.name.clone()))
            .chain(model.sequences.iter().map(|s| s.name.clone()))
            .collect();
        for raw in &mut raws {
            let mut name = ObjectName::new(raw.name.schema.clone(), clip(&raw.name.name));
            let mut n = 1;
            while taken.contains(&name) {
                n += 1;
                name = ObjectName::new(
                    raw.name.schema.clone(),
                    clip(&format!("{}#{n}", raw.name.name)),
                );
            }
            taken.insert(name.clone());
            raw.name = name;
        }
        let mut names: HashMap<(Class, Oid), ObjectName> = HashMap::new();
        names.extend(rels.iter().map(|(oid, n)| ((Class::Rel, *oid), n.clone())));
        names.extend(
            enums
                .iter()
                .map(|(oid, n)| ((Class::Type, *oid), n.clone())),
        );
        names.extend(
            raws.iter()
                .filter_map(|r| r.key.map(|k| (k, r.name.clone()))),
        );
        let mut from_catalog: HashMap<(Class, Oid), Vec<(Class, Oid)>> = HashMap::new();
        let rows = cx
            .tx
            .query(
                "SELECT CASE WHEN d.classid = 'pg_proc'::regclass THEN 'proc' WHEN d.classid = 'pg_policy'::regclass THEN 'policy'
                            WHEN d.classid IN ('pg_constraint'::regclass, 'pg_type'::regclass) THEN 'type'
                            ELSE 'rel' END AS owner_class,
                        CASE WHEN d.classid = 'pg_rewrite'::regclass THEN r.ev_class
                             WHEN d.classid = 'pg_constraint'::regclass THEN co.contypid ELSE d.objid END AS owner,
                        CASE WHEN d.refclassid = 'pg_proc'::regclass THEN 'proc'
                             WHEN d.refclassid = 'pg_type'::regclass AND coalesce(t.typrelid, 0) = 0 THEN 'type'
                             ELSE 'rel' END AS ref_class,
                        CASE WHEN d.refclassid = 'pg_type'::regclass AND coalesce(t.typrelid, 0) <> 0 THEN t.typrelid
                             ELSE d.refobjid END AS ref
                   FROM pg_depend d
                   LEFT JOIN pg_rewrite r ON d.classid = 'pg_rewrite'::regclass AND r.oid = d.objid
                   LEFT JOIN pg_constraint co ON d.classid = 'pg_constraint'::regclass AND co.oid = d.objid
                   LEFT JOIN pg_type dt ON d.classid = 'pg_type'::regclass AND dt.oid = d.objid
                   LEFT JOIN pg_type t ON d.refclassid = 'pg_type'::regclass AND t.oid = d.refobjid
                  WHERE d.classid IN ('pg_proc'::regclass, 'pg_rewrite'::regclass, 'pg_policy'::regclass,
                                      'pg_constraint'::regclass, 'pg_type'::regclass)
                    AND (d.classid <> 'pg_constraint'::regclass OR co.contypid <> 0)
                    AND (d.classid <> 'pg_type'::regclass OR dt.typtype = 'd')
                    AND d.refclassid IN ('pg_class'::regclass, 'pg_proc'::regclass, 'pg_type'::regclass)
                    AND d.deptype = 'n'",
                &[],
            )
            .map_err(db)?;
        let class = |s: &str| match s {
            "proc" => Class::Proc,
            "type" => Class::Type,
            "policy" => Class::Policy,
            _ => Class::Rel,
        };
        for r in &rows {
            from_catalog
                .entry((class(&r.col::<String>("owner_class")?), r.col("owner")?))
                .or_default()
                .push((class(&r.col::<String>("ref_class")?), r.col("ref")?));
        }
        let extensions: Vec<ObjectName> = raws
            .iter()
            .filter(|r| r.kind == SqlObjectKind::Extension)
            .map(|r| r.name.clone())
            .collect();
        for raw in raws {
            let mut depends: BTreeSet<ObjectName> = raw.depends.iter().cloned().collect();
            let found = raw
                .key
                .and_then(|k| from_catalog.get(&k))
                .into_iter()
                .flatten();
            depends.extend(
                raw.catalog_deps
                    .iter()
                    .chain(found)
                    .filter_map(|k| names.get(k).cloned()),
            );
            if raw.after_extensions {
                depends.extend(extensions.iter().cloned());
            }
            depends.remove(&raw.name);
            model.objects.push(
                SqlObject::new(raw.name, raw.kind, raw.create)
                    .drop_sql(raw.drop)
                    .depends_on(depends),
            );
        }
        model.schemas.sort();
        model.enums.sort_by(|a, b| a.name.cmp(&b.name));
        model.sequences.sort_by(|a, b| a.name.cmp(&b.name));
        model.tables.sort_by(|a, b| a.name.cmp(&b.name));
        model.objects.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(model)
    }
}

/// What the model cannot hold at all, found before anything is read.
#[allow(clippy::too_many_lines)] // one list of refusals, read top to bottom
fn reject_unsupported(cx: &mut Cx<'_, '_>) -> Result<(), PullError> {
    let rows = cx.rows(&format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, c.relkind::text AS kind, c.relispartition AS partition,
                c.relpersistence::text AS persistence
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname::text = ANY($1) AND {}
            AND (c.relkind IN ('p', 'm', 'f', 'c')
                 OR (c.relkind = 'r' AND (c.relispartition OR c.relpersistence <> 'p'
                                          OR EXISTS (SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid))))
          ORDER BY 1, 2",
        not_ext("pg_class", "c.oid")
    ))?;
    if let Some(r) = rows.first() {
        let (schema, name): (String, String) = (r.col("schema")?, r.col("name")?);
        let reason = match r.col::<String>("kind")?.as_str() {
            "p" => "partitioned tables are not supported",
            "m" => "materialized views are not supported",
            "f" => "foreign tables are not supported",
            "c" => "composite types are not supported",
            _ if r.col::<bool>("partition")? => "partitions are not supported",
            _ if r.col::<String>("persistence")? != "p" => "unlogged tables are not supported",
            _ => "table inheritance is not supported",
        };
        return Err(unsupported(format!("{schema}.{name}"), reason));
    }
    let rows = cx.rows(&format!(
        "SELECT n.nspname::text AS schema, t.typname::text AS name, t.typtype::text AS kind
           FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
          WHERE n.nspname::text = ANY($1) AND {}
            AND (t.typtype IN ('r', 'm') OR (t.typtype = 'b' AND t.typcategory <> 'A'))
          ORDER BY 1, 2",
        not_ext("pg_type", "t.oid")
    ))?;
    if let Some(r) = rows.first() {
        let reason = match r.col::<String>("kind")?.as_str() {
            "b" => "base types are not supported",
            _ => "range types are not supported",
        };
        return Err(unsupported(
            format!(
                "type {}.{}",
                r.col::<String>("schema")?,
                r.col::<String>("name")?
            ),
            reason,
        ));
    }
    let rows = cx.rows(&format!(
        "SELECT n.nspname::text AS schema, c.relname::text AS name, r.rulename::text AS rule
           FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE r.rulename <> '_RETURN' AND n.nspname::text = ANY($1) AND {}
          ORDER BY 1, 2, 3",
        not_ext("pg_class", "c.oid")
    ))?;
    if let Some(r) = rows.first() {
        return Err(unsupported(
            format!(
                "rule {} on {}.{}",
                r.col::<String>("rule")?,
                r.col::<String>("schema")?,
                r.col::<String>("name")?
            ),
            "rules are not supported",
        ));
    }
    // Objects of kinds the model has no place for, one catalog at a time.
    let named = |class: &str, alias: &str, ns: &str, name: &str, table: &str| {
        format!(
            "SELECT n.nspname::text || '.' || {alias}.{name}::text AS name FROM {table} {alias}
               JOIN pg_namespace n ON n.oid = {alias}.{ns}
              WHERE n.nspname::text = ANY($1) AND {alias}.oid >= 16384 AND {} ORDER BY 1",
            not_ext(class, &format!("{alias}.oid"))
        )
    };
    let kinds = [
        ("statistics object", named("pg_statistic_ext", "s", "stxnamespace", "stxname", "pg_statistic_ext")),
        ("collation", named("pg_collation", "c", "collnamespace", "collname", "pg_collation")),
        ("operator", named("pg_operator", "o", "oprnamespace", "oprname", "pg_operator")),
        ("operator class", named("pg_opclass", "o", "opcnamespace", "opcname", "pg_opclass")),
        ("operator family", named("pg_opfamily", "o", "opfnamespace", "opfname", "pg_opfamily")),
        ("text search configuration", named("pg_ts_config", "o", "cfgnamespace", "cfgname", "pg_ts_config")),
        ("text search dictionary", named("pg_ts_dict", "o", "dictnamespace", "dictname", "pg_ts_dict")),
        ("text search parser", named("pg_ts_parser", "o", "prsnamespace", "prsname", "pg_ts_parser")),
        ("text search template", named("pg_ts_template", "o", "tmplnamespace", "tmplname", "pg_ts_template")),
        ("conversion", named("pg_conversion", "o", "connamespace", "conname", "pg_conversion")),
        (
            "cast",
            format!(
                "SELECT c.castsource::regtype::text || ' -> ' || c.casttarget::regtype::text AS name FROM pg_cast c
                  WHERE c.oid >= 16384 AND {}
                    AND EXISTS (SELECT 1 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
                                 WHERE t.oid IN (c.castsource, c.casttarget) AND n.nspname::text = ANY($1))
                  ORDER BY 1",
                not_ext("pg_cast", "c.oid")
            ),
        ),
    ];
    for (kind, sql) in &kinds {
        if let Some(r) = cx.rows(sql)?.first() {
            return Err(unsupported(
                format!("{kind} {}", r.col::<String>("name")?),
                format!("{kind}s are not supported"),
            ));
        }
    }
    // Something a pulled object uses lives in a schema that is not pulled: the baseline would not apply on its own.
    let rows = cx.rows(
        "WITH owners AS (
           SELECT 'pg_class'::regclass AS cls, c.oid AS id, c.relnamespace AS ns FROM pg_class c
           UNION ALL SELECT 'pg_attrdef'::regclass, a.oid, c.relnamespace FROM pg_attrdef a JOIN pg_class c ON c.oid = a.adrelid
           UNION ALL SELECT 'pg_constraint'::regclass, co.oid, coalesce(c.relnamespace, t.typnamespace) FROM pg_constraint co
                       LEFT JOIN pg_class c ON c.oid = co.conrelid LEFT JOIN pg_type t ON t.oid = co.contypid
           UNION ALL SELECT 'pg_rewrite'::regclass, r.oid, c.relnamespace FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class
           UNION ALL SELECT 'pg_policy'::regclass, p.oid, c.relnamespace FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid
           UNION ALL SELECT 'pg_trigger'::regclass, g.oid, c.relnamespace FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid
           UNION ALL SELECT 'pg_proc'::regclass, p.oid, p.pronamespace FROM pg_proc p
           UNION ALL SELECT 'pg_type'::regclass, t.oid, t.typnamespace FROM pg_type t WHERE t.typtype = 'd'
         )
         SELECT pg_describe_object(d.classid, d.objid, d.objsubid) AS who,
                pg_describe_object(d.refclassid, d.refobjid, d.refobjsubid) AS what
           FROM pg_depend d JOIN owners o ON o.cls = d.classid AND o.id = d.objid
           JOIN pg_namespace own ON own.oid = o.ns
           JOIN LATERAL (SELECT CASE d.refclassid WHEN 'pg_proc'::regclass THEN (SELECT pronamespace FROM pg_proc WHERE oid = d.refobjid)
                                                  WHEN 'pg_type'::regclass THEN (SELECT typnamespace FROM pg_type WHERE oid = d.refobjid)
                                                  ELSE (SELECT relnamespace FROM pg_class WHERE oid = d.refobjid) END AS ns) ref ON true
           JOIN pg_namespace rn ON rn.oid = ref.ns
          WHERE d.deptype = 'n' AND d.refclassid IN ('pg_proc'::regclass, 'pg_type'::regclass, 'pg_class'::regclass)
            AND own.nspname::text = ANY($1) AND rn.nspname::text <> ALL($1)
            AND rn.nspname NOT IN ('pg_catalog', 'information_schema') AND rn.nspname !~ '^pg_toast'
            AND NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = d.refclassid AND x.objid = d.refobjid AND x.deptype = 'e')
          ORDER BY 1, 2",
    )?;
    if let Some(r) = rows.first() {
        return Err(unsupported(
            r.col::<String>("who")?,
            format!(
                "it uses {}, in a schema that is not pulled",
                r.col::<String>("what")?
            ),
        ));
    }
    let rows = cx
        .tx
        .query(
            &format!(
                "SELECT e.evtname::text AS name FROM pg_event_trigger e WHERE {} ORDER BY 1",
                not_ext("pg_event_trigger", "e.oid")
            ),
            &[],
        )
        .map_err(db)?;
    if let Some(r) = rows.first() {
        return Err(unsupported(
            format!("event trigger {}", r.col::<String>("name")?),
            "event triggers are not supported",
        ));
    }
    Ok(())
}

fn action(code: &str) -> ReferentialAction {
    match code {
        "r" => ReferentialAction::Restrict,
        "c" => ReferentialAction::Cascade,
        "n" => ReferentialAction::SetNull,
        "d" => ReferentialAction::SetDefault,
        _ => ReferentialAction::NoAction,
    }
}

/// A sequence with only the options that differ from what `CREATE SEQUENCE` defaults to (for a `bigint` sequence: the
/// type itself is not modelled, an `integer` sequence keeps its range as explicit bounds).
fn sequence(name: ObjectName, p: &SeqParams) -> Sequence {
    let ascending = p.increment > 0;
    let (default_min, default_max) = if ascending {
        (1, i64::MAX)
    } else {
        (i64::MIN, -1)
    };
    let default_start = if ascending { p.min } else { p.max };
    let mut s = Sequence::new(name);
    s.start = (p.start != default_start).then_some(p.start);
    s.increment = (p.increment != 1).then_some(p.increment);
    s.min_value = (p.min != default_min).then_some(p.min);
    s.max_value = (p.max != default_max).then_some(p.max);
    s.cache = (p.cache != 1).then_some(p.cache);
    s.cycle = p.cycle;
    s
}

/// `format_type()`'s spelling -> [`SqlType`]; anything the model has no variant for is `custom`.
fn parse_type(format: &str) -> SqlType {
    let simple = match format {
        "smallint" => Some(SqlType::SmallInt),
        "integer" => Some(SqlType::Integer),
        "bigint" => Some(SqlType::BigInt),
        "real" => Some(SqlType::Real),
        "double precision" => Some(SqlType::DoublePrecision),
        "boolean" => Some(SqlType::Boolean),
        "text" => Some(SqlType::Text),
        "uuid" => Some(SqlType::Uuid),
        "date" => Some(SqlType::Date),
        "bytea" => Some(SqlType::Bytea),
        "json" => Some(SqlType::Json),
        "jsonb" => Some(SqlType::Jsonb),
        "inet" => Some(SqlType::Inet),
        "cidr" => Some(SqlType::Cidr),
        "numeric" => Some(SqlType::Numeric {
            precision: None,
            scale: None,
        }),
        "character varying" => Some(SqlType::Varchar(None)),
        "interval" => Some(SqlType::Interval { precision: None }),
        _ => None,
    };
    simple
        .or_else(|| parameterized(format))
        .unwrap_or_else(|| SqlType::Custom(format.to_owned()))
}

/// `base(args)rest`, when `format` has exactly that shape.
fn split_call<'a>(format: &'a str, base: &str) -> Option<(&'a str, &'a str)> {
    let rest = format.strip_prefix(base)?.strip_prefix('(')?;
    rest.split_once(')')
}

fn parameterized(format: &str) -> Option<SqlType> {
    if let Some((args, "")) = split_call(format, "numeric") {
        let (p, s) = args
            .split_once(',')
            .map_or((args, None), |(p, s)| (p, Some(s)));
        return Some(SqlType::Numeric {
            precision: Some(p.trim().parse().ok()?),
            scale: s.map(|s| s.trim().parse()).transpose().ok()?,
        });
    }
    if let Some((n, "")) = split_call(format, "character varying") {
        return Some(SqlType::Varchar(Some(n.parse().ok()?)));
    }
    if let Some((n, "")) = split_call(format, "character") {
        return Some(SqlType::Char(Some(n.parse().ok()?)));
    }
    if let Some((n, "")) = split_call(format, "interval") {
        return Some(SqlType::Interval {
            precision: Some(n.parse().ok()?),
        });
    }
    for (base, timestamp) in [("timestamp", true), ("time", false)] {
        let Some(rest) = format.strip_prefix(base) else {
            continue;
        };
        let (precision, zone) = match rest.strip_prefix('(') {
            Some(inner) => {
                let (p, zone) = inner.split_once(')')?;
                (Some(p.parse().ok()?), zone)
            }
            None => (None, rest),
        };
        let with_time_zone = match zone {
            " with time zone" => true,
            " without time zone" => false,
            _ => continue,
        };
        return Some(if timestamp {
            SqlType::Timestamp {
                precision,
                with_time_zone,
            }
        } else {
            SqlType::Time {
                precision,
                with_time_zone,
            }
        });
    }
    None
}
