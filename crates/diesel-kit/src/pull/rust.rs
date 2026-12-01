//! `to_rust`: a [`Model`] as the text of a `schema!` definition that the macro accepts and that expands to an equal
//! model. Pure and deterministic; the macro's syntax is the contract (`diesel-kit-macros`).

use std::fmt::Write as _;

use crate::model::{
    Column, DefaultValue, Deferral, ForeignKey, IdentityKind, Index, IndexColumn, IndexKey,
    IndexMethod, Literal, Model, NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence,
    SortOrder, SqlObject, SqlObjectKind, SqlType, Table, Unique,
};

const INDENT: &str = "        ";

/// The Rust source of a module that defines `pub fn schema() -> diesel_kit::Model` with `model` as a `schema!`.
///
/// Names PostgreSQL's way: identifiers that are plain lowercase words are written bare, everything else as a string.
/// Defaults, generated expressions, checks and index expressions are SQL text; constraint names are written only
/// when they are not the ones PostgreSQL would choose.
#[must_use]
pub fn to_rust(model: &Model) -> String {
    let mut out = String::from(
        "// Written by `diesel-kit pull` from an existing database. This file is now the schema: edit it and run\n\
         // `diesel-kit generate`.\n\n\
         pub fn schema() -> diesel_kit::Model {\n    diesel_kit::schema! {\n",
    );
    let mut blocks: Vec<String> = Vec::new();
    blocks.extend(
        model
            .schemas
            .iter()
            .map(|s| format!("{INDENT}schema {};\n", ident(s))),
    );
    blocks.extend(model.enums.iter().map(|e| {
        let labels: Vec<String> = e.values.iter().map(|v| string(v)).collect();
        format!(
            "{INDENT}enum {} {{ {} }}\n",
            qname(&e.name),
            labels.join(", ")
        )
    }));
    blocks.extend(model.sequences.iter().map(sequence));
    blocks.extend(model.tables.iter().map(table));
    blocks.extend(model.objects.iter().map(raw));
    out.push_str(&blocks.join("\n"));
    out.push_str("    }\n}\n");
    out
}

/// A plain word the macro reads as a name without quotes.
fn bare(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !matches!(s, "_" | "true" | "false")
}

/// A name: bare when it can be, a string otherwise.
fn ident(s: &str) -> String {
    if bare(s) { s.to_owned() } else { string(s) }
}

/// A Rust string literal (escapes everything unusual, so any text round-trips).
fn string(s: &str) -> String {
    format!("{s:?}")
}

/// SQL text: a raw string when it can be written as one (multi-line bodies stay readable), an escaped one otherwise.
fn sql(s: &str) -> String {
    if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') || s.contains('\u{feff}') {
        return string(s);
    }
    let mut hashes = String::new();
    while s.contains(&format!("\"{hashes}")) {
        hashes.push('#');
    }
    format!("r{hashes}\"{s}\"{hashes}")
}

/// `name` in `public`, `schema.name` elsewhere (item names).
fn qname(n: &ObjectName) -> String {
    if n.schema == ObjectName::PUBLIC {
        ident(&n.name)
    } else {
        format!("{}.{}", ident(&n.schema), ident(&n.name))
    }
}

/// A reference to a table or object inside an argument: a lone string would be read as a string, so a name that is
/// not bare is always qualified (`public."Odd Name"`).
fn reference(n: &ObjectName) -> String {
    if n.schema == ObjectName::PUBLIC && bare(&n.name) {
        n.name.clone()
    } else {
        format!("{}.{}", ident(&n.schema), ident(&n.name))
    }
}

fn names(list: &[String]) -> String {
    list.iter().map(|c| ident(c)).collect::<Vec<_>>().join(", ")
}

fn sequence(s: &Sequence) -> String {
    let mut options: Vec<String> = Vec::new();
    for (key, value) in [
        ("start", s.start),
        ("increment", s.increment),
        ("min_value", s.min_value),
        ("max_value", s.max_value),
        ("cache", s.cache),
    ] {
        options.extend(value.map(|v| format!("{key} = {v}")));
    }
    if s.cycle {
        options.push("cycle".to_owned());
    }
    format!(
        "{INDENT}sequence {} {{ {} }}\n",
        qname(&s.name),
        options.join(", ")
    )
}

fn number<T: ToString>(n: Option<T>) -> String {
    n.map(|n| n.to_string()).unwrap_or_default()
}

fn sql_type(t: &SqlType) -> String {
    match t {
        SqlType::SmallInt => "smallint()".to_owned(),
        SqlType::Integer => "integer()".to_owned(),
        SqlType::BigInt => "bigint()".to_owned(),
        SqlType::Numeric {
            precision: None, ..
        } => "numeric()".to_owned(),
        SqlType::Numeric {
            precision: Some(p),
            scale: None,
        } => format!("numeric({p})"),
        SqlType::Numeric {
            precision: Some(p),
            scale: Some(s),
        } => format!("numeric({p}, {s})"),
        SqlType::Real => "real()".to_owned(),
        SqlType::DoublePrecision => "double()".to_owned(),
        SqlType::Boolean => "boolean()".to_owned(),
        SqlType::Text => "text()".to_owned(),
        SqlType::Varchar(n) => format!("varchar({})", number(*n)),
        SqlType::Char(n) => format!("char({})", number(*n)),
        SqlType::Uuid => "uuid()".to_owned(),
        SqlType::Date => "date()".to_owned(),
        SqlType::Time {
            precision,
            with_time_zone,
        } => format!(
            "{}({})",
            if *with_time_zone { "timetz" } else { "time" },
            number(*precision)
        ),
        SqlType::Timestamp {
            precision,
            with_time_zone,
        } => format!(
            "{}({})",
            if *with_time_zone {
                "timestamptz"
            } else {
                "timestamp"
            },
            number(*precision)
        ),
        SqlType::Interval { precision } => format!("interval({})", number(*precision)),
        SqlType::Bytea => "bytea()".to_owned(),
        SqlType::Json => "json()".to_owned(),
        SqlType::Jsonb => "jsonb()".to_owned(),
        SqlType::Inet => "inet()".to_owned(),
        SqlType::Cidr => "cidr()".to_owned(),
        // Always qualified: `public.mood()` cannot be mistaken for a built-in type.
        SqlType::Enum(n) => format!("{}.{}()", ident(&n.schema), ident(&n.name)),
        SqlType::Custom(sql) => format!("custom({})", string(sql)),
        SqlType::Array(inner) => {
            let mut element = &**inner;
            while let SqlType::Array(next) = element {
                element = next;
            }
            format!("{}.array()", sql_type(element))
        }
    }
}

fn literal_sql(l: &Literal) -> String {
    match l {
        Literal::Bool(b) => b.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::Number(n) | Literal::Text(n) => format!("'{}'", n.replace('\'', "''")),
    }
}

fn column(c: &Column) -> String {
    let mut s = format!("{}: {}", ident(&c.name), sql_type(&c.ty));
    if c.not_null && c.identity.is_none() {
        s.push_str(".not_null()");
    }
    match &c.default {
        Some(DefaultValue::Sql(d)) => {
            let _ = write!(s, ".default_sql({})", string(d));
        }
        // `pull` never produces literals; a model built by hand may.
        Some(DefaultValue::Literal(l)) => {
            let _ = write!(s, ".default_sql({})", string(&literal_sql(l)));
        }
        _ => {}
    }
    if let Some(g) = &c.generated {
        let _ = write!(s, ".generated_always_as({})", string(g));
    }
    match c.identity {
        Some(IdentityKind::Always) => s.push_str(".identity_always()"),
        Some(IdentityKind::ByDefault) => s.push_str(".identity_by_default()"),
        None => {}
    }
    s
}

fn action(a: ReferentialAction) -> Option<&'static str> {
    match a {
        ReferentialAction::Restrict => Some("restrict"),
        ReferentialAction::Cascade => Some("cascade"),
        ReferentialAction::SetNull => Some("set_null"),
        ReferentialAction::SetDefault => Some("set_default"),
        _ => None,
    }
}

fn foreign_key(f: &ForeignKey, unnamed: &str) -> String {
    let mut s = format!(
        "foreign_key([{}]).references({}, [{}])",
        names(&f.columns),
        reference(&f.references),
        names(&f.referenced_columns)
    );
    if f.name != unnamed {
        let _ = write!(s, ".name({})", string(&f.name));
    }
    if let Some(a) = action(f.on_delete) {
        let _ = write!(s, ".on_delete({a})");
    }
    if let Some(a) = action(f.on_update) {
        let _ = write!(s, ".on_update({a})");
    }
    match f.deferral {
        Some(Deferral::InitiallyImmediate) => s.push_str(".deferrable()"),
        Some(Deferral::InitiallyDeferred) => s.push_str(".initially_deferred()"),
        _ => {}
    }
    s
}

fn index_column(c: &IndexColumn) -> String {
    let mut s = match &c.key {
        IndexKey::Column(n) => ident(n),
        IndexKey::Expression(e) => format!("sql({})", string(e)),
    };
    if c.order == SortOrder::Desc {
        s.push_str(".desc()");
    }
    match c.nulls {
        Some(NullsOrder::First) => s.push_str(".nulls_first()"),
        Some(NullsOrder::Last) => s.push_str(".nulls_last()"),
        _ => {}
    }
    if let Some(o) = &c.opclass {
        let _ = write!(s, ".opclass({})", string(o));
    }
    s
}

fn index(i: &Index) -> String {
    let columns: Vec<String> = i.columns.iter().map(index_column).collect();
    let mut s = format!("index({}, [{}])", string(&i.name), columns.join(", "));
    if i.unique {
        s.push_str(".unique()");
    }
    match &i.method {
        IndexMethod::Hash => s.push_str(".using(hash)"),
        IndexMethod::Gist => s.push_str(".using(gist)"),
        IndexMethod::SpGist => s.push_str(".using(spgist)"),
        IndexMethod::Gin => s.push_str(".using(gin)"),
        IndexMethod::Brin => s.push_str(".using(brin)"),
        IndexMethod::Other(o) => {
            let _ = write!(s, ".using({})", string(o));
        }
        _ => {}
    }
    if let Some(w) = &i.where_clause {
        let _ = write!(s, ".where_sql({})", string(w));
    }
    if !i.include.is_empty() {
        let _ = write!(s, ".include([{}])", names(&i.include));
    }
    s
}

/// The entries that follow the columns. Names PostgreSQL would choose are left out: a throwaway table is built the way
/// the macro builds it (primary key, unique constraints, foreign keys) to find them.
fn constraints(t: &Table) -> Vec<String> {
    let mut probe = Table::new(t.name.clone());
    let mut out = Vec::new();
    if let Some(k) = &t.primary_key {
        let chosen = probe
            .clone()
            .primary_key(PrimaryKey::new(k.columns.clone()));
        let mut s = format!("primary_key([{}])", names(&k.columns));
        if chosen.primary_key.is_none_or(|c| c.name != k.name) {
            let _ = write!(s, ".name({})", string(&k.name));
        }
        out.push(s);
        probe.primary_key = Some(k.clone());
    }
    for u in &t.uniques {
        let chosen = probe.clone().unique(Unique::new(u.columns.clone()));
        let mut s = format!("unique([{}])", names(&u.columns));
        if chosen.uniques.last().is_none_or(|c| c.name != u.name) {
            let _ = write!(s, ".name({})", string(&u.name));
        }
        if u.nulls_not_distinct {
            s.push_str(".nulls_not_distinct()");
        }
        out.push(s);
        probe.uniques.push(u.clone());
    }
    for f in &t.foreign_keys {
        let chosen = probe.clone().foreign_key(ForeignKey::new(
            f.columns.clone(),
            f.references.clone(),
            f.referenced_columns.clone(),
        ));
        let unnamed = chosen.foreign_keys.last().map_or("", |c| c.name.as_str());
        out.push(foreign_key(f, unnamed));
        probe.foreign_keys.push(f.clone());
    }
    out.extend(t.indexes.iter().map(index));
    out.extend(
        t.checks
            .iter()
            .map(|c| format!("check({}, {})", string(&c.name), string(&c.expression))),
    );
    out
}

fn table(t: &Table) -> String {
    let mut s = String::new();
    if t.rls_enabled {
        let _ = writeln!(s, "{INDENT}#[row_level_security]");
    }
    let _ = writeln!(s, "{INDENT}table {} {{", qname(&t.name));
    for c in &t.columns {
        let _ = writeln!(s, "{INDENT}    {},", column(c));
    }
    let entries = constraints(t);
    if !entries.is_empty() && !t.columns.is_empty() {
        s.push('\n');
    }
    for e in entries {
        let _ = writeln!(s, "{INDENT}    {e},");
    }
    let _ = writeln!(s, "{INDENT}}}");
    s
}

fn raw(o: &SqlObject) -> String {
    let kind = match o.kind {
        SqlObjectKind::Function => "function",
        SqlObjectKind::Trigger => "trigger",
        SqlObjectKind::Policy => "policy",
        SqlObjectKind::Grant => "grant",
        SqlObjectKind::View => "view",
        SqlObjectKind::Extension => "extension",
        _ => "other",
    };
    let mut s = format!(
        "{INDENT}raw {} {{\n{INDENT}    kind = {kind},\n",
        qname(&o.name)
    );
    let _ = writeln!(s, "{INDENT}    create = {},", sql(&o.create));
    if let Some(d) = &o.drop {
        let _ = writeln!(s, "{INDENT}    drop = {},", sql(d));
    }
    if !o.depends_on.is_empty() {
        let deps: Vec<String> = o.depends_on.iter().map(reference).collect();
        let _ = writeln!(s, "{INDENT}    depends_on = [{}],", deps.join(", "));
    }
    let _ = writeln!(s, "{INDENT}}}");
    s
}
